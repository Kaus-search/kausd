//! Who is calling, and what they may do.
//!
//! Two questions, answered in that order and kept apart: `authenticate` turns
//! a request's credentials into an [`Identity`], and `authorize` decides
//! whether that identity may perform an [`Action`]. Mixing them is how
//! "authenticated" quietly comes to mean "allowed".
//!
//! # The default
//!
//! With no credentials file, Wagon authenticates nobody and permits everything,
//! which is what a laptop wants and what the test suite assumes. That mode
//! announces itself loudly at startup, because the failure it invites -- a
//! port open to a network nobody meant to expose -- is silent otherwise.
//!
//! With a credentials file, nothing is permitted that no role permits, and an
//! unauthenticated request is refused before it reaches a handler.
//!
//! # Reloading
//!
//! The credential set lives behind an [`ArcSwap`], not in a plain field, so
//! [`Authenticator::reload`] can replace it while the server is serving. A
//! reload that fails validation changes nothing: see that method for what
//! "nothing" is guaranteed to mean.

pub mod audit;
pub mod policy;
pub mod request;
pub mod secret;
pub mod store;

pub use audit::{AuditLog, Decision};
pub use policy::{Action, ClusterPrivilege, IndexGrant, IndexPrivilege, Role};
pub use store::{ApiKey, Credentials, User};

use arc_swap::ArcSwap;
use base64::Engine as _;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Who is making a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    /// No credentials were presented, and the server is configured to allow
    /// that. Carries whatever roles anonymous callers were granted, which is
    /// every role when no credentials file is configured at all.
    Anonymous { roles: Vec<String> },
    /// A user who presented a password.
    User { name: String, roles: Vec<String> },
    /// An API key.
    Key { id: String, roles: Vec<String> },
}

impl Identity {
    pub fn roles(&self) -> &[String] {
        match self {
            Identity::Anonymous { roles }
            | Identity::User { roles, .. }
            | Identity::Key { roles, .. } => roles,
        }
    }

    /// What to put in a log line. Never a secret, and never a password.
    pub fn name(&self) -> &str {
        match self {
            Identity::Anonymous { .. } => "anonymous",
            Identity::User { name, .. } => name,
            Identity::Key { id, .. } => id,
        }
    }

    /// Which of the three this is, for the audit record. A name alone is
    /// ambiguous -- a user and an API key may be called the same thing, and
    /// they are not the same principal.
    pub fn kind(&self) -> &'static str {
        match self {
            Identity::Anonymous { .. } => "anonymous",
            Identity::User { .. } => "user",
            Identity::Key { .. } => "key",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// No credentials, or credentials that do not verify. 401.
    Unauthenticated(&'static str),
    /// Verified, but not permitted. 403.
    Forbidden { who: String, what: String },
    /// More passwords are being verified at once than this node will spend
    /// cores on. 429.
    ///
    /// argon2 is slow on purpose, which makes an unauthenticated flood of
    /// distinct wrong passwords an efficient way to use up every core: the
    /// verification cache cannot help, because no guess repeats. Capping how
    /// many run at once bounds what that attack can take, and costs a
    /// legitimate caller nothing -- a repeat of a credential that has
    /// already verified is served from the cache and never reaches the cap.
    Busy,
}

impl AuthError {
    /// A short, stable word for the log and for the metric's label. Not
    /// shown to the caller: [`Display`](std::fmt::Display) is deliberately
    /// vaguer, because telling "no such user" from "wrong password" apart
    /// is how an attacker learns which names are worth attacking. An
    /// operator reading their own logs is not that attacker.
    pub fn reason(&self) -> &'static str {
        match self {
            AuthError::Unauthenticated(why) => why,
            AuthError::Forbidden { .. } => "forbidden",
            AuthError::Busy => "busy",
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Deliberately vague. "no such user" and "wrong password" are the
            // same answer here, because telling them apart is how an attacker
            // learns which names are worth attacking.
            AuthError::Unauthenticated(_) => write!(f, "missing or invalid credentials"),
            AuthError::Forbidden { who, what } => {
                write!(f, "{who} is not permitted to {what}")
            }
            AuthError::Busy => write!(
                f,
                "too many credentials are being verified at once; try again shortly"
            ),
        }
    }
}

impl std::error::Error for AuthError {}

/// How long a verified password is remembered. Short, because it is also how
/// long a password removed from the file keeps working.
const CACHE_TTL: Duration = Duration::from_secs(60);
/// Bounded so that a flood of distinct credentials cannot grow it without end.
const CACHE_MAX: usize = 4096;

#[derive(Default)]
struct VerifiedCache {
    entries: HashMap<[u8; 32], (Vec<String>, Instant)>,
}

impl VerifiedCache {
    fn get(&self, key: &[u8; 32]) -> Option<Vec<String>> {
        let (roles, at) = self.entries.get(key)?;
        (at.elapsed() < CACHE_TTL).then(|| roles.clone())
    }

    /// Forget everything. Called when the credentials file is reloaded: the
    /// cache holds the roles a credential had under the *old* file, so a
    /// password that was changed, or a role that was taken away, would
    /// otherwise keep working for up to [`CACHE_TTL`].
    fn clear(&mut self) {
        self.entries.clear();
    }

    fn put(&mut self, key: [u8; 32], roles: Vec<String>) {
        if self.entries.len() >= CACHE_MAX {
            let now = Instant::now();
            self.entries
                .retain(|_, (_, at)| now.duration_since(*at) < CACHE_TTL);
            // Still full: every entry is live, so drop some rather than grow.
            // Whoever is dropped pays one argon2 next time and no more.
            if self.entries.len() >= CACHE_MAX {
                let doomed: Vec<[u8; 32]> =
                    self.entries.keys().take(CACHE_MAX / 4).copied().collect();
                for k in doomed {
                    self.entries.remove(&k);
                }
            }
        }
        self.entries.insert(key, (roles, Instant::now()));
    }
}

/// What a reload replaced the credential set with. Logged, so that an
/// operator who sends SIGHUP can see from the log that it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reloaded {
    pub users: usize,
    pub api_keys: usize,
    pub roles: usize,
}

/// The server's answer to both questions.
pub struct Authenticator {
    /// None means no credentials file: authenticate nobody, permit
    /// everything. `Some` holds the live set, swappable while serving.
    ///
    /// Whether this is `None` is fixed for the life of the process. A reload
    /// can only replace one set of credentials with another, never turn a
    /// secured node into an open one: that would be a configuration change
    /// delivered by a signal, and the thing it would change is the whole
    /// point of the file.
    creds: Option<ArcSwap<Credentials>>,
    /// Password verifications running right now, and the most allowed.
    in_flight: std::sync::atomic::AtomicUsize,
    max_in_flight: usize,
    /// Roles given to a request that presents no credentials. Empty means
    /// credentials are required.
    anonymous_roles: Vec<String>,
    cache: Mutex<VerifiedCache>,
    /// Where every decision is recorded, when `--audit-log` asked for one.
    audit: Option<Arc<AuditLog>>,
}

impl Authenticator {
    /// No authentication and no authorization. The default, and what every
    /// existing test and local run gets.
    pub fn open() -> Arc<Self> {
        Arc::new(Authenticator {
            creds: None,
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            max_in_flight: verification_cap(),
            anonymous_roles: Vec::new(),
            cache: Mutex::new(VerifiedCache::default()),
            audit: None,
        })
    }

    /// Authentication required, except for whatever `anonymous_roles` allows.
    pub fn secured(creds: Credentials, anonymous_roles: Vec<String>) -> Result<Arc<Self>, String> {
        Self::secured_with(creds, anonymous_roles, None)
    }

    /// As [`Authenticator::secured`], and record every decision.
    pub fn secured_with(
        creds: Credentials,
        anonymous_roles: Vec<String>,
        audit: Option<Arc<AuditLog>>,
    ) -> Result<Arc<Self>, String> {
        check_anonymous_roles(&creds, &anonymous_roles)?;
        Ok(Arc::new(Authenticator {
            creds: Some(ArcSwap::from_pointee(creds)),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            max_in_flight: verification_cap(),
            anonymous_roles,
            cache: Mutex::new(VerifiedCache::default()),
            audit,
        }))
    }

    /// True when no credentials file is configured, so everything is allowed.
    pub fn is_open(&self) -> bool {
        self.creds.is_none()
    }

    /// Read the credentials file again and, if it is good, make it the live
    /// one.
    ///
    /// What is guaranteed when this returns `Err`: the credential set that
    /// was serving before the call is still serving. The new file is read,
    /// parsed and fully validated -- every role defined, every password hash
    /// an argon2 hash, every `--anonymous-role` still a role that exists --
    /// *before* anything is swapped, and the swap is a single atomic store.
    /// There is no window in which the node has half a file, no credentials,
    /// or a set that refuses everybody. A truncated file caught mid-write by
    /// a signal is an `Err` and a loud log line, and the node keeps serving.
    ///
    /// The verification cache is emptied on success, and that is load-
    /// bearing. A *removed* user already stops working the moment the swap
    /// lands, because [`Authenticator::basic`] looks the name up in the live
    /// file before it consults the cache -- but a user whose **password** or
    /// **roles** changed would otherwise keep the old ones for up to
    /// [`CACHE_TTL`], which is exactly the 60-second window this reload
    /// exists to close. Emptying it costs one argon2 per live credential,
    /// once, and the cap on concurrent verifications bounds what that burst
    /// can take.
    pub fn reload(&self, path: &Path) -> Result<Reloaded, String> {
        let Some(slot) = &self.creds else {
            return Err(
                "this node was started without --auth-file, so there are no credentials \
                 to reload. It authenticates nobody and permits everything; restart it \
                 with --auth-file to change that"
                    .to_string(),
            );
        };
        let next = Credentials::load(path)?;
        check_anonymous_roles(&next, &self.anonymous_roles)?;
        let report = Reloaded {
            users: next.users.len(),
            api_keys: next.api_keys.len(),
            roles: next.roles.len(),
        };
        slot.store(Arc::new(next));
        self.cache.lock().clear();
        Ok(report)
    }

    /// Turn an `Authorization` header into an identity.
    ///
    /// `Basic` and `ApiKey` are both understood. Anything else is refused
    /// rather than ignored: a client sending `Bearer` is trying to
    /// authenticate, and treating it as anonymous would be the wrong answer
    /// in whichever direction turned out to matter.
    /// The name a request claimed, without checking it.
    ///
    /// Only for the log line written when authentication fails. An operator
    /// looking at a burst of 401s needs to know which account is being
    /// guessed at, and after the failure there is no identity to ask.
    ///
    /// Returns the username for basic auth and the scheme for anything
    /// else. Never the secret: an API key that failed is still a secret,
    /// and one mistyped into the wrong field would otherwise be written to
    /// a log file in the clear.
    pub fn attempted(header: Option<&str>) -> String {
        let Some(header) = header.map(str::trim).filter(|h| !h.is_empty()) else {
            return "<none>".to_string();
        };
        let (scheme, rest) = header.split_once(' ').unwrap_or((header, ""));
        if !scheme.eq_ignore_ascii_case("basic") {
            return scheme.to_lowercase();
        }
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(rest.trim())
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok())
            .and_then(|pair| pair.split_once(':').map(|(user, _)| user.to_string()))
            .unwrap_or_else(|| "<unreadable>".to_string())
    }

    pub fn authenticate(&self, header: Option<&str>) -> Result<Identity, AuthError> {
        let out = self.authenticate_inner(header);
        // Only the failures are recorded here. A success is recorded by
        // `authorize`, which knows the index and the verb as well as the
        // name -- two lines per request would say the same thing twice and
        // double what the audit log costs.
        if let (Some(audit), Err(e)) = (&self.audit, &out) {
            audit.record(&Decision {
                event: "authenticate",
                principal: &Self::attempted(header),
                principal_kind: "unauthenticated",
                action: None,
                allowed: false,
                reason: Some(e.reason()),
            });
        }
        out
    }

    fn authenticate_inner(&self, header: Option<&str>) -> Result<Identity, AuthError> {
        let Some(slot) = &self.creds else {
            return Ok(Identity::Anonymous { roles: Vec::new() });
        };
        let guard = slot.load();
        let creds: &Credentials = &guard;

        let Some(header) = header.map(str::trim).filter(|h| !h.is_empty()) else {
            return if self.anonymous_roles.is_empty() {
                Err(AuthError::Unauthenticated("no credentials"))
            } else {
                Ok(Identity::Anonymous {
                    roles: self.anonymous_roles.clone(),
                })
            };
        };

        let (scheme, rest) = header.split_once(' ').unwrap_or((header, ""));
        if scheme.eq_ignore_ascii_case("basic") {
            self.basic(creds, rest.trim())
        } else if scheme.eq_ignore_ascii_case("apikey") {
            self.api_key(creds, rest.trim())
        } else {
            Err(AuthError::Unauthenticated("unsupported scheme"))
        }
    }

    fn basic(&self, creds: &Credentials, encoded: &str) -> Result<Identity, AuthError> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| AuthError::Unauthenticated("basic credentials are not base64"))?;
        let text = String::from_utf8(raw)
            .map_err(|_| AuthError::Unauthenticated("basic credentials are not UTF-8"))?;
        // Split on the first colon only: a password may contain colons.
        let (name, password) = text.split_once(':').ok_or(AuthError::Unauthenticated(
            "basic credentials have no colon",
        ))?;

        let Some(user) = creds.users.get(name) else {
            // Spend the time a real verification would, so that the absence
            // of a user cannot be read off the clock.
            secret::waste_time_like_a_verification();
            return Err(AuthError::Unauthenticated("no such user"));
        };

        let key = secret::cache_key(name, password);
        if let Some(roles) = self.cache.lock().get(&key) {
            return Ok(Identity::User {
                name: name.to_string(),
                roles,
            });
        }

        let Some(_permit) = Permit::take(self) else {
            return Err(AuthError::Busy);
        };
        if !secret::password_matches(password, &user.password_hash) {
            return Err(AuthError::Unauthenticated("wrong password"));
        }
        self.cache.lock().put(key, user.roles.clone());
        Ok(Identity::User {
            name: name.to_string(),
            roles: user.roles.clone(),
        })
    }

    fn api_key(&self, creds: &Credentials, encoded: &str) -> Result<Identity, AuthError> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| AuthError::Unauthenticated("api key is not base64"))?;
        let text = String::from_utf8(raw)
            .map_err(|_| AuthError::Unauthenticated("api key is not UTF-8"))?;
        let (id, offered) = text
            .split_once(secret::API_KEY_SEPARATOR)
            .ok_or(AuthError::Unauthenticated("api key has no separator"))?;

        let Some(key) = creds.api_keys.get(id) else {
            return Err(AuthError::Unauthenticated("no such api key"));
        };
        if !secret::api_key_matches(offered, &key.digest) {
            return Err(AuthError::Unauthenticated("wrong api key"));
        }
        if key.expired_at(now_unix()) {
            return Err(AuthError::Unauthenticated("api key has expired"));
        }
        Ok(Identity::Key {
            id: id.to_string(),
            roles: key.roles.clone(),
        })
    }

    /// May this identity do this?
    pub fn authorize(&self, who: &Identity, action: &Action) -> Result<(), AuthError> {
        let Some(slot) = &self.creds else {
            // Nothing is checked and so nothing is recorded: with no
            // credentials file there is no identity to attribute a request
            // to, and a log of "anonymous read posts" repeated for every
            // request would be an audit trail that names nobody. An audit
            // log needs --auth-file, and --audit-log says so at startup.
            return Ok(());
        };
        let guard = slot.load();
        let permitted = who.roles().iter().any(|name| {
            guard
                .roles
                .get(name)
                .is_some_and(|role| role.permits(action))
        });
        if let Some(audit) = &self.audit {
            audit.record(&Decision {
                event: "authorize",
                principal: who.name(),
                principal_kind: who.kind(),
                action: Some(action),
                allowed: permitted,
                reason: (!permitted).then_some("forbidden"),
            });
        }
        if permitted {
            Ok(())
        } else {
            Err(AuthError::Forbidden {
                who: who.name().to_string(),
                what: describe(action),
            })
        }
    }
}

/// Every `--anonymous-role` has to name a role the file defines, on the
/// first load and on every reload. A file that drops the role named here
/// would otherwise leave anonymous callers holding a role that grants
/// nothing, which looks like a working configuration and refuses every
/// anonymous request.
fn check_anonymous_roles(creds: &Credentials, anonymous_roles: &[String]) -> Result<(), String> {
    for r in anonymous_roles {
        if !creds.roles.contains_key(r) {
            return Err(format!(
                "--anonymous-role {r:?} is not a role in the credentials file"
            ));
        }
    }
    Ok(())
}

/// How many argon2 verifications may run at once.
///
/// Half the cores, so a flood cannot take the machine and leave nothing for
/// the searches it is meant to be serving. Never below two: on a one-core
/// box a cap of zero would refuse everybody.
fn verification_cap() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() / 2)
        .unwrap_or(2)
        .max(2)
}

/// Holds one verification slot, and gives it back however the caller leaves.
struct Permit<'a>(&'a Authenticator);

impl<'a> Permit<'a> {
    fn take(auth: &'a Authenticator) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let taken = auth.in_flight.fetch_add(1, Ordering::AcqRel);
        if taken >= auth.max_in_flight {
            auth.in_flight.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Permit(auth))
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0
            .in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

fn describe(action: &Action) -> String {
    match action {
        Action::Read(i) => format!("read {i}"),
        Action::Write(i) => format!("write to {i}"),
        Action::Manage(i) => format!("manage {i}"),
        Action::Monitor => "monitor this cluster".into(),
        Action::Administer => "administer this cluster".into(),
        Action::ReadAny => "read every index".into(),
        Action::WriteAny => "write to every index".into(),
        Action::ManageAny => "manage every index".into(),
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic(user: &str, pass: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    fn api(id: &str, sec: &str) -> String {
        format!(
            "ApiKey {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{id}:{sec}"))
        )
    }

    fn creds() -> (Credentials, String) {
        let key = secret::generate_api_key();
        let json = format!(
            r#"{{
              "users": {{
                "admin": {{"password_hash": "{}", "roles": ["super"]}},
                "reader": {{"password_hash": "{}", "roles": ["ro"]}},
                "nobody": {{"password_hash": "{}", "roles": []}}
              }},
              "api_keys": {{
                "shipper": {{"digest": "{}", "roles": ["writer"]}}
              }},
              "roles": {{
                "super":  {{"cluster": ["all"]}},
                "ro":     {{"indices": [{{"names": ["posts*"], "privileges": ["read"]}}]}},
                "writer": {{"indices": [{{"names": ["posts"],  "privileges": ["write"]}}]}}
              }}
            }}"#,
            secret::hash_password("admin-pw").unwrap(),
            secret::hash_password("reader-pw").unwrap(),
            secret::hash_password("nobody-pw").unwrap(),
            key.digest,
        );
        (Credentials::from_json(&json).unwrap(), key.secret)
    }

    fn secured() -> (Arc<Authenticator>, String) {
        let (c, s) = creds();
        (Authenticator::secured(c, vec![]).unwrap(), s)
    }

    #[test]
    fn with_no_file_everything_is_allowed_and_nobody_is_authenticated() {
        let a = Authenticator::open();
        let who = a.authenticate(None).unwrap();
        assert_eq!(who, Identity::Anonymous { roles: vec![] });
        assert!(a.authorize(&who, &Action::Administer).is_ok());
        assert!(a.authorize(&who, &Action::Write("anything".into())).is_ok());
    }

    #[test]
    fn with_a_file_no_credentials_is_a_401() {
        let (a, _) = secured();
        assert!(matches!(
            a.authenticate(None),
            Err(AuthError::Unauthenticated(_))
        ));
    }

    #[test]
    fn a_right_password_authenticates() {
        let (a, _) = secured();
        let who = a.authenticate(Some(&basic("admin", "admin-pw"))).unwrap();
        assert_eq!(who.name(), "admin");
    }

    #[test]
    fn a_wrong_password_does_not() {
        let (a, _) = secured();
        assert!(a.authenticate(Some(&basic("admin", "nope"))).is_err());
    }

    #[test]
    fn an_unknown_user_does_not() {
        let (a, _) = secured();
        assert!(a.authenticate(Some(&basic("ghost", "any"))).is_err());
    }

    #[test]
    fn a_password_with_a_colon_in_it_works() {
        let json = format!(
            r#"{{"users":{{"u":{{"password_hash":"{}","roles":["r"]}}}},
                 "roles":{{"r":{{"cluster":["monitor"]}}}}}}"#,
            secret::hash_password("a:b:c").unwrap()
        );
        let a = Authenticator::secured(Credentials::from_json(&json).unwrap(), vec![]).unwrap();
        assert!(a.authenticate(Some(&basic("u", "a:b:c"))).is_ok());
    }

    #[test]
    fn an_api_key_authenticates_and_a_wrong_one_does_not() {
        let (a, sec) = secured();
        assert_eq!(
            a.authenticate(Some(&api("shipper", &sec))).unwrap().name(),
            "shipper"
        );
        assert!(a.authenticate(Some(&api("shipper", "wrong"))).is_err());
        assert!(a.authenticate(Some(&api("ghost", &sec))).is_err());
    }

    #[test]
    fn an_expired_api_key_is_refused() {
        let k = secret::generate_api_key();
        let json = format!(
            r#"{{"api_keys":{{"old":{{"digest":"{}","roles":["r"],"expires_at":1}}}},
                 "roles":{{"r":{{"cluster":["monitor"]}}}}}}"#,
            k.digest
        );
        let a = Authenticator::secured(Credentials::from_json(&json).unwrap(), vec![]).unwrap();
        let e = a.authenticate(Some(&api("old", &k.secret))).unwrap_err();
        assert!(matches!(e, AuthError::Unauthenticated(_)));
    }

    #[test]
    fn an_unsupported_scheme_is_refused_rather_than_ignored() {
        let (a, _) = secured();
        assert!(a.authenticate(Some("Bearer something")).is_err());
        assert!(a.authenticate(Some("Negotiate x")).is_err());
    }

    #[test]
    fn roles_decide_what_an_authenticated_caller_may_do() {
        let (a, sec) = secured();

        let admin = a.authenticate(Some(&basic("admin", "admin-pw"))).unwrap();
        assert!(a.authorize(&admin, &Action::Administer).is_ok());
        assert!(a
            .authorize(&admin, &Action::Write("anything".into()))
            .is_ok());

        let reader = a.authenticate(Some(&basic("reader", "reader-pw"))).unwrap();
        assert!(a.authorize(&reader, &Action::Read("posts".into())).is_ok());
        assert!(a
            .authorize(&reader, &Action::Read("posts-2026".into()))
            .is_ok());
        assert!(a
            .authorize(&reader, &Action::Write("posts".into()))
            .is_err());
        assert!(a
            .authorize(&reader, &Action::Read("secrets".into()))
            .is_err());
        assert!(a.authorize(&reader, &Action::Administer).is_err());

        let shipper = a.authenticate(Some(&api("shipper", &sec))).unwrap();
        assert!(a
            .authorize(&shipper, &Action::Write("posts".into()))
            .is_ok());
        assert!(a
            .authorize(&shipper, &Action::Read("posts".into()))
            .is_err());
    }

    #[test]
    fn authenticating_with_no_roles_permits_nothing() {
        let (a, _) = secured();
        let who = a.authenticate(Some(&basic("nobody", "nobody-pw"))).unwrap();
        assert!(a.authorize(&who, &Action::Read("posts".into())).is_err());
        assert!(a.authorize(&who, &Action::Monitor).is_err());
    }

    #[test]
    fn anonymous_roles_let_unauthenticated_requests_through_that_far_and_no_further() {
        let (c, _) = creds();
        let a = Authenticator::secured(c, vec!["ro".into()]).unwrap();
        let who = a.authenticate(None).unwrap();
        assert!(a.authorize(&who, &Action::Read("posts".into())).is_ok());
        assert!(a.authorize(&who, &Action::Write("posts".into())).is_err());
        assert!(a.authorize(&who, &Action::Administer).is_err());
    }

    #[test]
    fn an_anonymous_role_that_does_not_exist_stops_the_server_starting() {
        let (c, _) = creds();
        assert!(Authenticator::secured(c, vec!["ghost".into()]).is_err());
    }

    #[test]
    fn the_cache_returns_the_same_answer_as_a_cold_verification() {
        let (a, _) = secured();
        let first = a.authenticate(Some(&basic("admin", "admin-pw"))).unwrap();
        let second = a.authenticate(Some(&basic("admin", "admin-pw"))).unwrap();
        assert_eq!(first, second);
        // And a wrong password still fails after a right one was cached: the
        // cache is keyed by the secret, not by the user.
        assert!(a.authenticate(Some(&basic("admin", "wrong"))).is_err());
    }

    #[test]
    fn the_cache_makes_repeat_verification_much_cheaper() {
        let (a, _) = secured();
        let h = basic("admin", "admin-pw");
        let cold = std::time::Instant::now();
        a.authenticate(Some(&h)).unwrap();
        let cold = cold.elapsed();
        let warm = std::time::Instant::now();
        for _ in 0..50 {
            a.authenticate(Some(&h)).unwrap();
        }
        let warm = warm.elapsed() / 50;
        assert!(
            warm * 5 < cold,
            "a cached verification ({warm:?}) should be far cheaper than argon2 ({cold:?})"
        );
    }

    #[test]
    fn the_verification_cap_bounds_what_a_password_flood_can_take() {
        let (a, _) = secured();
        let cap = a.max_in_flight;
        // Hold every slot, as a flood of distinct wrong passwords would.
        let held: Vec<_> = (0..cap).map(|_| Permit::take(&a).unwrap()).collect();
        assert!(Permit::take(&a).is_none(), "the cap did not hold");

        // With every slot taken, a cold verification is refused rather than
        // queued behind argon2.
        let e = a.authenticate(Some(&basic("admin", "a-new-wrong-password")));
        assert_eq!(e.unwrap_err(), AuthError::Busy);

        drop(held);
        // And once they are given back, the right password works again.
        assert!(a.authenticate(Some(&basic("admin", "admin-pw"))).is_ok());
    }

    #[test]
    fn a_cached_credential_does_not_need_a_slot() {
        // The legitimate case must not be refused while an attack is under
        // way: a credential that has already verified is served from the
        // cache and never reaches the cap.
        let (a, _) = secured();
        a.authenticate(Some(&basic("admin", "admin-pw"))).unwrap();
        let _held: Vec<_> = (0..a.max_in_flight)
            .map(|_| Permit::take(&a).unwrap())
            .collect();
        assert!(
            a.authenticate(Some(&basic("admin", "admin-pw"))).is_ok(),
            "a cached credential was refused because an attacker filled the slots"
        );
    }

    #[test]
    fn an_api_key_does_not_need_a_slot_either() {
        // SHA-256 is cheap; there is nothing here worth capping.
        let (a, sec) = secured();
        let _held: Vec<_> = (0..a.max_in_flight)
            .map(|_| Permit::take(&a).unwrap())
            .collect();
        assert!(a.authenticate(Some(&api("shipper", &sec))).is_ok());
    }

    #[test]
    fn the_error_shown_to_a_client_does_not_say_which_half_was_wrong() {
        let (a, _) = secured();
        let no_user = a.authenticate(Some(&basic("ghost", "x"))).unwrap_err();
        let bad_pw = a.authenticate(Some(&basic("admin", "x"))).unwrap_err();
        assert_eq!(no_user.to_string(), bad_pw.to_string());
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use std::io::Write as _;

    fn basic(user: &str, pass: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    /// A credentials file with the named users, each with the password
    /// `<name>-pw` and the role `ro`.
    fn file_with(dir: &Path, users: &[(&str, &str)]) -> std::path::PathBuf {
        let path = dir.join("creds.json");
        write(&path, users);
        path
    }

    fn write(path: &Path, users: &[(&str, &str)]) {
        let body: Vec<String> = users
            .iter()
            .map(|(name, pw)| {
                format!(
                    r#""{name}": {{"password_hash": "{}", "roles": ["ro"]}}"#,
                    secret::hash_password(pw).unwrap()
                )
            })
            .collect();
        let json = format!(
            r#"{{"users": {{{}}},
                 "roles": {{"ro": {{"indices": [{{"names": ["*"], "privileges": ["read"]}}]}}}}}}"#,
            body.join(",")
        );
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(json.as_bytes()).unwrap();
    }

    fn from(path: &Path, anonymous: Vec<String>) -> Arc<Authenticator> {
        Authenticator::secured(Credentials::load(path).unwrap(), anonymous).unwrap()
    }

    #[test]
    fn a_credential_removed_from_the_file_stops_working_after_a_reload() {
        // The gap this closes: before, this took a restart, and until the
        // restart the removed credential was a live one.
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("stays", "stays-pw"), ("goes", "goes-pw")]);
        let a = from(&path, vec![]);
        assert!(a.authenticate(Some(&basic("goes", "goes-pw"))).is_ok());

        write(&path, &[("stays", "stays-pw")]);
        a.reload(&path).expect("the new file is valid");

        assert!(
            a.authenticate(Some(&basic("goes", "goes-pw"))).is_err(),
            "a credential deleted from the file still authenticates"
        );
        assert!(
            a.authenticate(Some(&basic("stays", "stays-pw"))).is_ok(),
            "the reload took out a credential that is still in the file"
        );
    }

    #[test]
    fn a_changed_password_takes_effect_at_once_rather_than_after_the_cache() {
        // The verification cache is keyed by name *and* secret, so the old
        // password would hit its own warm entry and keep working for the
        // cache's whole TTL. This is why a reload empties the cache.
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("u", "old-pw")]);
        let a = from(&path, vec![]);
        // Warm the cache with the old password.
        assert!(a.authenticate(Some(&basic("u", "old-pw"))).is_ok());

        write(&path, &[("u", "new-pw")]);
        a.reload(&path).unwrap();

        assert!(
            a.authenticate(Some(&basic("u", "old-pw"))).is_err(),
            "the old password still verifies from the cache after a reload"
        );
        assert!(a.authenticate(Some(&basic("u", "new-pw"))).is_ok());
    }

    #[test]
    fn a_credential_added_to_the_file_works_after_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("a", "a-pw")]);
        let auth = from(&path, vec![]);
        assert!(auth.authenticate(Some(&basic("b", "b-pw"))).is_err());

        write(&path, &[("a", "a-pw"), ("b", "b-pw")]);
        let r = auth.reload(&path).unwrap();
        assert_eq!(r.users, 2);
        assert!(auth.authenticate(Some(&basic("b", "b-pw"))).is_ok());
    }

    #[test]
    fn a_malformed_file_on_reload_leaves_the_old_credentials_in_place() {
        // The failure mode that matters most. A half-written file, a bad
        // edit, a signal that arrived mid-save: none of them may leave the
        // node with no credentials, and none of them may leave it refusing
        // everybody.
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("u", "u-pw")]);
        let a = from(&path, vec![]);

        for rubbish in [
            "{",                                                                        // truncated mid-write
            "",   // truncated to nothing
            "{}", // valid JSON, no credentials
            r#"{"users":{"u":{"password_hash":"hunter2","roles":["ro"]}},"roles":{}}"#, // plaintext
            r#"{"users":{"u":{"password_hash":"$argon2id$v=19$m=1,t=1,p=1$c2FsdHNhbHQ$aaaa","roles":["ghost"]}},"roles":{}}"#, // undefined role
        ] {
            std::fs::write(&path, rubbish).unwrap();
            let e = a.reload(&path).expect_err("{rubbish:?} should not load");
            assert!(!e.is_empty());
            assert!(
                a.authenticate(Some(&basic("u", "u-pw"))).is_ok(),
                "a reload of {rubbish:?} disarmed the server"
            );
            let who = a.authenticate(Some(&basic("u", "u-pw"))).unwrap();
            assert!(
                a.authorize(&who, &Action::Read("posts".into())).is_ok(),
                "a reload of {rubbish:?} left the node refusing a permitted request"
            );
        }
    }

    #[test]
    fn a_file_that_has_gone_missing_leaves_the_old_credentials_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("u", "u-pw")]);
        let a = from(&path, vec![]);
        std::fs::remove_file(&path).unwrap();
        assert!(a.reload(&path).is_err());
        assert!(a.authenticate(Some(&basic("u", "u-pw"))).is_ok());
    }

    #[test]
    fn a_reload_that_would_drop_an_anonymous_role_is_refused() {
        // `--anonymous-role ro` with no `ro` in the file is a server whose
        // anonymous callers hold a role that grants nothing. It is refused
        // at startup, so it is refused here too.
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("u", "u-pw")]);
        let a = from(&path, vec!["ro".to_string()]);
        let who = a.authenticate(None).unwrap();
        assert!(a.authorize(&who, &Action::Read("posts".into())).is_ok());

        let h = secret::hash_password("u-pw").unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"users":{{"u":{{"password_hash":"{h}","roles":["other"]}}}},
                     "roles":{{"other":{{"cluster":["monitor"]}}}}}}"#
            ),
        )
        .unwrap();
        let e = a.reload(&path).expect_err("the anonymous role is gone");
        assert!(e.contains("anonymous-role"), "{e}");

        let who = a.authenticate(None).unwrap();
        assert!(
            a.authorize(&who, &Action::Read("posts".into())).is_ok(),
            "the refused reload took the anonymous role away anyway"
        );
    }

    #[test]
    fn reloading_a_node_that_has_no_credentials_file_is_an_error_and_changes_nothing() {
        // An open node must not become a secured one by signal, and a
        // signal sent to one by mistake must not break it.
        let a = Authenticator::open();
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("u", "u-pw")]);
        let e = a.reload(&path).unwrap_err();
        assert!(e.contains("--auth-file"), "{e}");
        assert!(a.is_open());
        let who = a.authenticate(None).unwrap();
        assert!(a.authorize(&who, &Action::Administer).is_ok());
    }

    #[test]
    fn a_reload_does_not_make_a_secured_node_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("u", "u-pw")]);
        let a = from(&path, vec![]);
        a.reload(&path).unwrap();
        assert!(!a.is_open());
        assert!(a.authenticate(None).is_err());
    }

    #[test]
    fn reloading_while_requests_are_in_flight_never_shows_a_half_file() {
        // The swap is a single atomic store of a fully validated set, so a
        // concurrent reader sees the old file or the new one and never a
        // mixture. Hammered from several threads because that is the only
        // way this would ever show up.
        let dir = tempfile::tempdir().unwrap();
        let path = file_with(dir.path(), &[("a", "a-pw"), ("b", "b-pw")]);
        let auth = from(&path, vec![]);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let readers: Vec<_> = (0..4)
            .map(|_| {
                let auth = auth.clone();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut seen = 0u32;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        // `a` is in every version of the file, so it must
                        // never be refused *as invalid* on any of them.
                        //
                        // `Busy` is a legitimate answer and not a failure of
                        // that guarantee: a reload empties the verification
                        // cache, so every request in flight has to go back
                        // through argon2 at once and the concurrency cap
                        // sheds the excess. The caller gets 429 and retries.
                        // Treating that as a pass is not papering over a
                        // race -- the race would be `a` coming back
                        // Unauthenticated, which is what this asserts can
                        // never happen.
                        match auth.authenticate(Some(&basic("a", "a-pw"))) {
                            Ok(_) => seen += 1,
                            Err(AuthError::Busy) => {}
                            Err(e) => panic!(
                                "a credential present in every version was \
                                 refused as invalid: {e:?}"
                            ),
                        }
                    }
                    seen
                })
            })
            .collect();

        for i in 0..20 {
            if i % 2 == 0 {
                write(&path, &[("a", "a-pw")]);
            } else {
                write(&path, &[("a", "a-pw"), ("b", "b-pw")]);
            }
            auth.reload(&path).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let total: u32 = readers.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(total > 0, "the readers never ran");
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use parking_lot::Mutex as PlMutex;

    #[derive(Clone, Default)]
    struct Shared(Arc<PlMutex<Vec<u8>>>);

    impl std::io::Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn records(&self) -> Vec<serde_json::Value> {
            String::from_utf8(self.0.lock().clone())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    fn basic(user: &str, pass: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    /// `reader` may read `posts*` and nothing else.
    fn audited(anonymous: Vec<String>) -> (Arc<Authenticator>, Shared) {
        let buf = Shared::default();
        let json = format!(
            r#"{{"users": {{"reader": {{"password_hash": "{}", "roles": ["ro"]}}}},
                 "roles": {{"ro": {{"indices": [{{"names": ["posts*"], "privileges": ["read"]}}]}}}}}}"#,
            secret::hash_password("reader-pw").unwrap()
        );
        let auth = Authenticator::secured_with(
            Credentials::from_json(&json).unwrap(),
            anonymous,
            Some(AuditLog::to_writer(Box::new(buf.clone()))),
        )
        .unwrap();
        (auth, buf)
    }

    #[test]
    fn a_permitted_request_is_recorded_with_who_and_what() {
        let (auth, buf) = audited(vec![]);
        let who = auth
            .authenticate(Some(&basic("reader", "reader-pw")))
            .unwrap();
        auth.authorize(&who, &Action::Read("posts".into())).unwrap();

        let recs = buf.records();
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0]["event"], "authorize");
        assert_eq!(recs[0]["principal"], "reader");
        assert_eq!(recs[0]["principal_kind"], "user");
        assert_eq!(recs[0]["action"], "read");
        assert_eq!(recs[0]["index"], "posts");
        assert_eq!(recs[0]["decision"], "allow");
    }

    #[test]
    fn a_refused_request_appears_in_the_audit_log() {
        let (auth, buf) = audited(vec![]);
        let who = auth
            .authenticate(Some(&basic("reader", "reader-pw")))
            .unwrap();
        assert!(auth
            .authorize(&who, &Action::Write("posts".into()))
            .is_err());

        let recs = buf.records();
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0]["decision"], "deny");
        assert_eq!(recs[0]["principal"], "reader");
        assert_eq!(recs[0]["action"], "write");
        assert_eq!(recs[0]["index"], "posts");
        assert_eq!(recs[0]["reason"], "forbidden");
    }

    #[test]
    fn a_failed_authentication_is_recorded_without_the_credential() {
        let (auth, buf) = audited(vec![]);
        assert!(auth
            .authenticate(Some(&basic("reader", "hunter2")))
            .is_err());

        let recs = buf.records();
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0]["event"], "authenticate");
        assert_eq!(recs[0]["principal"], "reader");
        assert_eq!(recs[0]["principal_kind"], "unauthenticated");
        assert_eq!(recs[0]["decision"], "deny");

        let text = String::from_utf8(buf.0.lock().clone()).unwrap();
        assert!(
            !text.contains("hunter2"),
            "the password reached the audit log: {text}"
        );
    }

    #[test]
    fn an_api_key_that_fails_is_recorded_by_scheme_and_not_by_value() {
        // A key mistyped into the wrong field is still somebody's live key,
        // and a prefix of it is a head start. The scheme is all that is
        // written.
        let (auth, buf) = audited(vec![]);
        let secret = "wagon-secret-value-abcdefgh";
        assert!(auth
            .authenticate(Some(&format!("ApiKey {secret}")))
            .is_err());
        let text = String::from_utf8(buf.0.lock().clone()).unwrap();
        assert_eq!(buf.records()[0]["principal"], "apikey");
        assert!(!text.contains("abcdefgh"), "{text}");
        assert!(!text.contains(secret), "{text}");
    }

    #[test]
    fn an_anonymous_request_is_recorded_as_anonymous() {
        // Not "no record": an audit log that leaves out the requests nobody
        // authenticated for cannot answer who read an index on a server
        // with --anonymous-role.
        let (auth, buf) = audited(vec!["ro".to_string()]);
        let who = auth.authenticate(None).unwrap();
        auth.authorize(&who, &Action::Read("posts".into())).unwrap();
        assert!(auth.authorize(&who, &Action::Administer).is_err());

        let recs = buf.records();
        assert_eq!(recs.len(), 2, "{recs:?}");
        for r in &recs {
            assert_eq!(r["principal"], "anonymous");
            assert_eq!(r["principal_kind"], "anonymous");
        }
        assert_eq!(recs[0]["decision"], "allow");
        assert_eq!(recs[1]["decision"], "deny");
        assert_eq!(recs[1]["action"], "administer");
    }

    #[test]
    fn a_request_with_no_credentials_at_all_is_recorded_as_none() {
        let (auth, buf) = audited(vec![]);
        assert!(auth.authenticate(None).is_err());
        let recs = buf.records();
        assert_eq!(recs[0]["principal"], "<none>");
        assert_eq!(recs[0]["reason"], "no credentials");
    }

    #[test]
    fn one_request_writes_one_record() {
        // Two lines per request would double what auditing costs and say
        // the same thing twice: a success is recorded once, by `authorize`.
        let (auth, buf) = audited(vec![]);
        let who = auth
            .authenticate(Some(&basic("reader", "reader-pw")))
            .unwrap();
        auth.authorize(&who, &Action::Read("posts".into())).unwrap();
        assert_eq!(buf.records().len(), 1);
    }

    #[test]
    fn nothing_is_recorded_when_no_audit_log_is_configured() {
        // The default. Opt-in means opt-in.
        let json = format!(
            r#"{{"users": {{"u": {{"password_hash": "{}", "roles": []}}}},
                 "roles": {{}}}}"#,
            secret::hash_password("pw").unwrap()
        );
        let auth = Authenticator::secured(Credentials::from_json(&json).unwrap(), vec![]).unwrap();
        let who = auth.authenticate(Some(&basic("u", "pw"))).unwrap();
        assert!(auth.authorize(&who, &Action::Read("posts".into())).is_err());
        // Nothing to assert on but the absence of a panic and of a sink:
        // the point is that the path with no audit log does not take one.
        assert!(auth.audit.is_none());
    }

    /// What `--audit-log` costs, in isolation, to whatever machine runs it.
    ///
    /// Ignored, because it is a measurement and not an assertion: run it
    /// with `cargo test --release -p wagon-auth -- --ignored --nocapture`.
    /// The number in the README came from here.
    #[test]
    #[ignore = "a measurement, not a test"]
    fn measure_what_an_audit_record_costs() {
        let dir = tempfile::tempdir().unwrap();
        let json = format!(
            r#"{{"users": {{"reader": {{"password_hash": "{}", "roles": ["ro"]}}}},
                 "roles": {{"ro": {{"indices": [{{"names": ["posts*"], "privileges": ["read"]}}]}}}}}}"#,
            secret::hash_password("reader-pw").unwrap()
        );
        let creds = Credentials::from_json(&json).unwrap();
        let action = Action::Read("posts".into());
        let n = 200_000;

        let measure = |auth: Arc<Authenticator>| {
            let who = auth
                .authenticate(Some(&basic("reader", "reader-pw")))
                .unwrap();
            for _ in 0..1000 {
                let _ = auth.authorize(&who, &action);
            }
            let t = std::time::Instant::now();
            for _ in 0..n {
                let _ = auth.authorize(&who, &action);
            }
            t.elapsed() / n
        };

        let plain = measure(Authenticator::secured(creds.clone(), vec![]).unwrap());
        let to_file = measure(
            Authenticator::secured_with(
                creds,
                vec![],
                Some(AuditLog::to_file(&dir.path().join("audit.jsonl")).unwrap()),
            )
            .unwrap(),
        );
        println!("authorize without an audit log: {plain:?}");
        println!("authorize with  an audit log:   {to_file:?}");
        println!("the audit log adds:             {:?}", to_file - plain);
    }

    #[test]
    fn writing_a_record_costs_far_less_than_the_request_it_describes() {
        // What `--audit-log` costs, measured rather than asserted about.
        // The bound is deliberately loose -- this runs on whatever machine
        // CI gives it -- and it is still three orders of magnitude below
        // the ~3 ms a search takes.
        let (auth, _buf) = audited(vec![]);
        let who = auth
            .authenticate(Some(&basic("reader", "reader-pw")))
            .unwrap();
        let action = Action::Read("posts".into());
        // Warm up, so the first allocation is not in the sample.
        for _ in 0..100 {
            auth.authorize(&who, &action).unwrap();
        }
        let n = 10_000;
        let t = std::time::Instant::now();
        for _ in 0..n {
            auth.authorize(&who, &action).unwrap();
        }
        let each = t.elapsed() / n;
        assert!(
            each < std::time::Duration::from_micros(100),
            "an audited authorization took {each:?}, which is more than this should \
             ever cost; see the README's note on what auditing costs"
        );
    }
}

#[cfg(test)]
mod attempted_tests {
    use super::*;

    fn basic(user: &str, password: &str) -> String {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        format!("Basic {encoded}")
    }

    #[test]
    fn the_username_is_what_gets_logged() {
        let header = basic("alice", "hunter2");
        assert_eq!(Authenticator::attempted(Some(&header)), "alice");
    }

    #[test]
    fn the_password_is_never_in_what_gets_logged() {
        // The whole point of this function. A password that reached a log
        // file would be worse than the failed login it was recording.
        let header = basic("alice", "hunter2");
        let logged = Authenticator::attempted(Some(&header));
        assert!(!logged.contains("hunter2"), "{logged}");
        let raw = header.split_once(' ').unwrap().1;
        assert!(
            !logged.contains(raw),
            "the encoded pair is the password too"
        );
    }

    #[test]
    fn an_api_key_is_reported_by_scheme_and_not_by_value() {
        // A key that failed is still a secret, and one mistyped into the
        // wrong field is somebody's real key.
        let logged = Authenticator::attempted(Some("ApiKey wagon_live_abcdef123456"));
        assert_eq!(logged, "apikey");
        assert!(!logged.contains("abcdef"), "{logged}");
    }

    #[test]
    fn no_credentials_is_said_rather_than_left_blank() {
        assert_eq!(Authenticator::attempted(None), "<none>");
        assert_eq!(Authenticator::attempted(Some("   ")), "<none>");
    }

    #[test]
    fn rubbish_does_not_panic_and_does_not_echo_itself() {
        for header in ["Basic !!!!not-base64", "Basic", "Bearer x", "::::"] {
            let logged = Authenticator::attempted(Some(header));
            assert!(!logged.is_empty(), "{header}");
            // Nothing after the scheme is ever repeated back, whatever it
            // was: a caller must not be able to write a chosen string into
            // the operator's log by sending it as a credential.
            if let Some((_, rest)) = header.split_once(' ') {
                if !rest.is_empty() {
                    assert!(!logged.contains(rest), "{header} -> {logged}");
                }
            }
        }
    }

    #[test]
    fn a_reason_is_short_and_stable_where_the_message_is_vague() {
        // The caller is told nothing useful; the operator is told what
        // happened. Both from the same error.
        let e = AuthError::Unauthenticated("no credentials");
        assert_eq!(e.reason(), "no credentials");
        assert_eq!(e.to_string(), "missing or invalid credentials");
        assert_eq!(AuthError::Busy.reason(), "busy");
    }
}
