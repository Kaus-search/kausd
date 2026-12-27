//! The credentials file: what it looks like, and what makes one invalid.
//!
//! One JSON file holds users, API keys and roles. It is read at startup and
//! again on SIGHUP, through [`crate::Authenticator::reload`], so rotating a
//! credential does not mean restarting the node. Nothing here writes the
//! file, because a server that can rewrite its own credentials is a server
//! whose credentials an attacker can rewrite.
//!
//! Loading is strict. A role named by a user but not defined, a password hash
//! that does not parse, an empty name: each stops the server from starting
//! rather than being skipped. The alternative is a server that runs with a
//! policy nobody wrote -- usually a smaller one than intended, occasionally a
//! larger one, and in both cases one that looks fine in the file.

use crate::policy::Role;
use crate::secret;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    /// An argon2 hash, as `wagon-auth hash-password` prints it. Never a
    /// password in the clear: the field name says hash so that a file with a
    /// plain password in it fails to verify rather than working.
    pub password_hash: String,
    #[serde(default)]
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKey {
    /// SHA-256 of the secret, base64. See `secret.rs` for why this one is not
    /// argon2.
    pub digest: String,
    #[serde(default)]
    pub roles: Vec<String>,
    /// Unix seconds. Absent means it does not expire, which is worth avoiding
    /// for anything handed to a third party.
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// Free text, for whoever reads the file later.
    #[serde(default)]
    pub note: Option<String>,
}

impl ApiKey {
    pub fn expired_at(&self, now_unix: i64) -> bool {
        matches!(self.expires_at, Some(t) if now_unix >= t)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(default)]
    pub users: BTreeMap<String, User>,
    #[serde(default)]
    pub api_keys: BTreeMap<String, ApiKey>,
    #[serde(default)]
    pub roles: BTreeMap<String, Role>,
}

impl Credentials {
    pub fn from_json(text: &str) -> Result<Self, String> {
        let c: Credentials = serde_json::from_str(text)
            .map_err(|e| format!("the credentials file is not valid JSON: {e}"))?;
        c.check()?;
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading the credentials file {}: {e}", path.display()))?;
        warn_if_world_readable(path);
        Self::from_json(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Everything that makes a file wrong in a way that would otherwise show
    /// up as a puzzling 403 much later.
    fn check(&self) -> Result<(), String> {
        if self.users.is_empty() && self.api_keys.is_empty() {
            return Err(
                "no users and no API keys: nothing could authenticate. To run without \
                 authentication, leave --auth-file unset and pass --allow-anonymous."
                    .into(),
            );
        }
        for (name, u) in &self.users {
            if name.trim().is_empty() {
                return Err("a user has an empty name".into());
            }
            if u.password_hash.trim().is_empty() {
                return Err(format!("user {name} has an empty password_hash"));
            }
            if !u.password_hash.starts_with("$argon2") {
                return Err(format!(
                    "user {name}'s password_hash is not an argon2 hash. If you put a \
                     password here in the clear, hash it with `wagond hash-password`."
                ));
            }
            self.check_roles(&u.roles, &format!("user {name}"))?;
        }
        for (id, k) in &self.api_keys {
            if id.trim().is_empty() {
                return Err("an API key has an empty id".into());
            }
            if id.contains(secret::API_KEY_SEPARATOR) {
                return Err(format!(
                    "API key id {id:?} contains {:?}, which separates the id from the \
                     secret on the wire and so cannot appear in an id",
                    secret::API_KEY_SEPARATOR
                ));
            }
            if k.digest.trim().is_empty() {
                return Err(format!("API key {id} has an empty digest"));
            }
            self.check_roles(&k.roles, &format!("API key {id}"))?;
        }
        Ok(())
    }

    fn check_roles(&self, roles: &[String], who: &str) -> Result<(), String> {
        if roles.is_empty() {
            // Permitted, and worth saying out loud: it authenticates and can
            // then do nothing at all.
            tracing::warn!(
                who,
                "has no roles, so every request from it will be refused"
            );
        }
        for r in roles {
            if !self.roles.contains_key(r) {
                return Err(format!(
                    "{who} has role {r:?}, which is not defined. Define it, or remove it \
                     -- an undefined role grants nothing, and silently granting nothing \
                     is how a typo becomes an outage."
                ));
            }
        }
        Ok(())
    }
}

/// A credentials file other local users can read is a credentials file they
/// have. Worth saying, not worth refusing to start over: Kubernetes mounts
/// secrets world-readable inside the container, where it is the container
/// boundary doing the work.
fn warn_if_world_readable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(path) {
            let mode = m.permissions().mode() & 0o077;
            if mode != 0 {
                tracing::warn!(
                    path = %path.display(),
                    mode = format!("{:o}", m.permissions().mode() & 0o777),
                    "the credentials file is readable by other users on this machine"
                );
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_admin(extra: &str) -> String {
        let h = secret::hash_password("pw").unwrap();
        format!(
            r#"{{"users":{{"admin":{{"password_hash":"{h}","roles":["super"]}}}},
                "roles":{{"super":{{"cluster":["all"]}}}}{extra}}}"#
        )
    }

    #[test]
    fn a_minimal_file_loads() {
        let c = Credentials::from_json(&with_admin("")).unwrap();
        assert_eq!(c.users.len(), 1);
        assert!(c.roles.contains_key("super"));
    }

    #[test]
    fn an_empty_file_is_refused() {
        let e = Credentials::from_json("{}").unwrap_err();
        assert!(e.contains("nothing could authenticate"), "{e}");
    }

    #[test]
    fn an_undefined_role_is_refused() {
        let h = secret::hash_password("pw").unwrap();
        let j = format!(
            r#"{{"users":{{"a":{{"password_hash":"{h}","roles":["ghost"]}}}},"roles":{{}}}}"#
        );
        let e = Credentials::from_json(&j).unwrap_err();
        assert!(e.contains("not defined"), "{e}");
    }

    #[test]
    fn a_plaintext_password_is_refused() {
        let j = r#"{"users":{"a":{"password_hash":"hunter2","roles":[]}},"roles":{}}"#;
        let e = Credentials::from_json(j).unwrap_err();
        assert!(e.contains("not an argon2 hash"), "{e}");
    }

    #[test]
    fn an_api_key_id_may_not_contain_the_separator() {
        let j = r#"{"api_keys":{"a:b":{"digest":"x","roles":[]}},"roles":{}}"#;
        let e = Credentials::from_json(j).unwrap_err();
        assert!(e.contains("separates the id"), "{e}");
    }

    #[test]
    fn expiry_is_read_in_unix_seconds() {
        let k = ApiKey {
            digest: "x".into(),
            roles: vec![],
            expires_at: Some(100),
            note: None,
        };
        assert!(!k.expired_at(99));
        assert!(
            k.expired_at(100),
            "expiry is inclusive: at the second, it is over"
        );
        assert!(k.expired_at(101));
        let forever = ApiKey {
            expires_at: None,
            ..k
        };
        assert!(!forever.expired_at(i64::MAX));
    }

    #[test]
    fn a_file_with_only_api_keys_loads() {
        let j = r#"{"api_keys":{"k":{"digest":"x","roles":["r"]}},
                    "roles":{"r":{"cluster":["monitor"]}}}"#;
        assert!(Credentials::from_json(j).is_ok());
    }
}
