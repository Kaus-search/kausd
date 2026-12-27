//! What a caller is allowed to do.
//!
//! The shape is Elasticsearch's, because people arrive already knowing it: a
//! role grants cluster privileges and grants index privileges over name
//! patterns, and an identity holds roles. What is deliberately not
//! Elasticsearch's is the default. Here, nothing is permitted unless some role
//! permits it, and a request whose required privilege cannot be worked out is
//! refused rather than waved through. An authorization layer that fails open
//! is worse than none, because it is believed.

use serde::{Deserialize, Serialize};

/// What a request wants to do. Derived from its method and path in one place
/// (`crate::request`), so a new route cannot quietly arrive unguarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Search, count, get, explain, analyze: reading documents back.
    Read(String),
    /// Index, update, delete, bulk, refresh: changing documents.
    Write(String),
    /// Create, delete, or reshape an index, and alias changes.
    Manage(String),
    /// Health, metrics, readiness: operational facts, no document content.
    Monitor,
    /// Role changes, snapshots, repositories, log level: running the server.
    Administer,
    /// A request that may touch indices the path does not name: `/_search`
    /// with no index, `/_bulk` whose lines each name their own. The set
    /// cannot be known from the path, so these are permitted only by a grant
    /// over every index. Narrowing them by reading the body and filtering
    /// results is a real feature and a much larger one; refusing is the
    /// answer that cannot leak a document.
    ReadAny,
    WriteAny,
    ManageAny,
}

impl Action {
    /// The index this action is about, if it is about one.
    pub fn index(&self) -> Option<&str> {
        match self {
            Action::Read(i) | Action::Write(i) | Action::Manage(i) => Some(i),
            _ => None,
        }
    }

    /// True for the actions whose set of indices the path does not pin down.
    pub fn spans_every_index(&self) -> bool {
        matches!(self, Action::ReadAny | Action::WriteAny | Action::ManageAny)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexPrivilege {
    Read,
    Write,
    Manage,
    /// Every index privilege, including ones added in later versions.
    All,
}

impl IndexPrivilege {
    fn covers(self, action: &Action) -> bool {
        match (self, action) {
            (IndexPrivilege::All, _) => true,
            (IndexPrivilege::Read, Action::Read(_) | Action::ReadAny) => true,
            (IndexPrivilege::Write, Action::Write(_) | Action::WriteAny) => true,
            (IndexPrivilege::Manage, Action::Manage(_) | Action::ManageAny) => true,
            // Write does not imply read. A pipeline that only ships documents
            // should not be able to read the index back, and saying so costs
            // one more grant in the file.
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterPrivilege {
    /// Health, metrics, readiness.
    Monitor,
    /// Snapshots, repositories, role changes, log level.
    Manage,
    All,
}

impl ClusterPrivilege {
    fn covers(self, action: &Action) -> bool {
        match (self, action) {
            (ClusterPrivilege::All, _) => true,
            (ClusterPrivilege::Manage, Action::Administer) => true,
            // Managing the cluster implies being able to look at it.
            (ClusterPrivilege::Manage, Action::Monitor) => true,
            (ClusterPrivilege::Monitor, Action::Monitor) => true,
            _ => false,
        }
    }
}

/// Index privileges over a set of name patterns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexGrant {
    /// Glob patterns. `*` matches any run of characters, including none.
    pub names: Vec<String>,
    pub privileges: Vec<IndexPrivilege>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Role {
    #[serde(default)]
    pub cluster: Vec<ClusterPrivilege>,
    #[serde(default)]
    pub indices: Vec<IndexGrant>,
}

impl Role {
    /// Does this role alone permit the action?
    pub fn permits(&self, action: &Action) -> bool {
        // A cluster-wide `all` is the superuser grant and covers everything.
        if self
            .cluster
            .iter()
            .any(|c| matches!(c, ClusterPrivilege::All))
        {
            return true;
        }
        if action.spans_every_index() {
            // Only a grant that literally covers every index will do. A
            // caller holding `posts*` must not reach an all-index search by
            // leaving the index out of the path.
            return self.indices.iter().any(|g| {
                g.privileges.iter().any(|p| p.covers(action))
                    && g.names.iter().any(|pat| pat == "*")
            });
        }
        match action.index() {
            None => self.cluster.iter().any(|c| c.covers(action)),
            Some(index) => self.indices.iter().any(|g| {
                g.privileges.iter().any(|p| p.covers(action))
                    && g.names.iter().any(|pat| matches_pattern(pat, index))
            }),
        }
    }
}

/// Glob match: `*` stands for any run of characters, including none. No other
/// metacharacter is special, so an index whose name contains `?` or `[` is
/// matched literally rather than surprising whoever wrote the pattern.
///
/// Two-pointer with backtracking: linear in the common case and never
/// exponential, which a naive recursive matcher is on input like `a*a*a*a*b`.
pub fn matches_pattern(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    // Where to resume if the current `*` turns out to have matched too little.
    let (mut star, mut resume) = (usize::MAX, 0usize);

    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = pi;
            resume = ni;
            pi += 1;
        } else if pi < p.len() && p[pi] == n[ni] {
            pi += 1;
            ni += 1;
        } else if star != usize::MAX {
            // Give the last `*` one more character and try again.
            pi = star + 1;
            resume += 1;
            ni = resume;
        } else {
            return false;
        }
    }
    // Trailing `*`s can match nothing.
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(cluster: &[ClusterPrivilege], names: &[&str], privs: &[IndexPrivilege]) -> Role {
        Role {
            cluster: cluster.to_vec(),
            indices: vec![IndexGrant {
                names: names.iter().map(|s| s.to_string()).collect(),
                privileges: privs.to_vec(),
            }],
        }
    }

    #[test]
    fn a_read_grant_permits_reading_and_nothing_else() {
        let r = role(&[], &["posts"], &[IndexPrivilege::Read]);
        assert!(r.permits(&Action::Read("posts".into())));
        assert!(!r.permits(&Action::Write("posts".into())));
        assert!(!r.permits(&Action::Manage("posts".into())));
        assert!(!r.permits(&Action::Administer));
        assert!(!r.permits(&Action::Monitor));
    }

    #[test]
    fn write_does_not_imply_read() {
        let r = role(&[], &["posts"], &[IndexPrivilege::Write]);
        assert!(r.permits(&Action::Write("posts".into())));
        assert!(
            !r.permits(&Action::Read("posts".into())),
            "a shipping pipeline should not read the index back by default"
        );
    }

    #[test]
    fn a_grant_does_not_reach_another_index() {
        let r = role(&[], &["posts"], &[IndexPrivilege::All]);
        assert!(r.permits(&Action::Read("posts".into())));
        assert!(!r.permits(&Action::Read("secrets".into())));
    }

    #[test]
    fn patterns_match_a_prefix_but_not_a_different_name() {
        let r = role(&[], &["posts-*"], &[IndexPrivilege::Read]);
        assert!(r.permits(&Action::Read("posts-2026".into())));
        assert!(r.permits(&Action::Read("posts-".into())));
        assert!(!r.permits(&Action::Read("posts".into())));
        assert!(!r.permits(&Action::Read("other-posts-2026".into())));
    }

    #[test]
    fn cluster_all_covers_indices_too() {
        let r = role(&[ClusterPrivilege::All], &[], &[]);
        assert!(r.permits(&Action::Read("anything".into())));
        assert!(r.permits(&Action::Manage("anything".into())));
        assert!(r.permits(&Action::Administer));
    }

    #[test]
    fn cluster_monitor_does_not_administer_or_read_documents() {
        let r = role(&[ClusterPrivilege::Monitor], &[], &[]);
        assert!(r.permits(&Action::Monitor));
        assert!(!r.permits(&Action::Administer));
        assert!(!r.permits(&Action::Read("posts".into())));
    }

    #[test]
    fn an_empty_role_permits_nothing() {
        let r = Role::default();
        for a in [
            Action::Read("i".into()),
            Action::Write("i".into()),
            Action::Manage("i".into()),
            Action::Monitor,
            Action::Administer,
        ] {
            assert!(
                !r.permits(&a),
                "{a:?} should not be permitted by an empty role"
            );
        }
    }

    #[test]
    fn an_any_index_action_needs_a_grant_over_every_index() {
        let narrow = role(&[], &["posts*"], &[IndexPrivilege::All]);
        assert!(narrow.permits(&Action::Read("posts".into())));
        assert!(
            !narrow.permits(&Action::ReadAny),
            "leaving the index out of the path must not widen a narrow grant"
        );
        assert!(!narrow.permits(&Action::WriteAny));
        assert!(!narrow.permits(&Action::ManageAny));

        let wide = role(&[], &["*"], &[IndexPrivilege::Read]);
        assert!(wide.permits(&Action::ReadAny));
        assert!(
            !wide.permits(&Action::WriteAny),
            "read does not imply write"
        );

        let su = role(&[ClusterPrivilege::All], &[], &[]);
        assert!(su.permits(&Action::ReadAny));
        assert!(su.permits(&Action::WriteAny));
        assert!(su.permits(&Action::ManageAny));
    }

    #[test]
    fn a_grant_listing_many_patterns_including_star_still_covers_any() {
        let r = role(&[], &["posts*", "*"], &[IndexPrivilege::Read]);
        assert!(r.permits(&Action::ReadAny));
    }

    #[test]
    fn glob_basics() {
        assert!(matches_pattern("*", "anything"));
        assert!(matches_pattern("*", ""));
        assert!(matches_pattern("a*c", "abc"));
        assert!(matches_pattern("a*c", "ac"));
        assert!(matches_pattern("a*c", "abbbbc"));
        assert!(!matches_pattern("a*c", "abd"));
        assert!(matches_pattern("logs-*-2026", "logs-app-2026"));
        assert!(!matches_pattern("logs-*-2026", "logs-app-2025"));
        assert!(matches_pattern("exact", "exact"));
        assert!(!matches_pattern("exact", "exactly"));
        assert!(!matches_pattern("exactly", "exact"));
    }

    #[test]
    fn glob_does_not_blow_up_on_the_pathological_case() {
        // A recursive matcher takes exponential time on this. If this test
        // ever hangs, someone has replaced the matcher with one that does.
        assert!(!matches_pattern(
            "a*a*a*a*a*a*a*b",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaac"
        ));
    }

    #[test]
    fn other_glob_metacharacters_are_literal() {
        assert!(matches_pattern("a?c", "a?c"));
        assert!(!matches_pattern("a?c", "abc"));
        assert!(matches_pattern("a[b]c", "a[b]c"));
    }

    #[test]
    fn a_star_does_not_let_one_pattern_cover_a_dotted_system_index_by_accident() {
        // `*` does match a leading dot -- that is the documented behaviour,
        // and this test is here so that changing it is a deliberate act with
        // a failing test rather than a surprise.
        assert!(matches_pattern("*", ".internal"));
        assert!(!matches_pattern("posts*", ".internal"));
    }
}
