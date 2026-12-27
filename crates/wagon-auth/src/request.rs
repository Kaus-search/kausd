//! What privilege a request needs, worked out from its method and path.
//!
//! One function decides this for every route, so that a route added without a
//! thought about permissions is refused rather than open. Everything this
//! function does not recognise is refused: `None` means no, not "probably
//! fine". There is a test in `wagon-api` that reads the router's source and
//! asserts every registered path reaches an arm here, so adding a route and
//! forgetting this file fails the build rather than the audit.
//!
//! # Why the path is decoded first
//!
//! Axum's `Path` extractor percent-decodes before a handler sees an index
//! name. If this file matched the raw path instead, the two would disagree
//! about what index a request names -- and an authorization check that
//! inspects a different name than the handler acts on is not a check. So the
//! same decoding happens here, once, before anything is matched.

use crate::policy::Action;

/// What a request must be permitted to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Required {
    /// Answered without authenticating: the liveness and readiness probes.
    /// Kubernetes cannot present credentials, and a probe that 401s takes the
    /// pod down. Neither reveals anything about documents.
    Nothing,
    /// The privilege the caller needs.
    Action(Action),
}

/// The privilege this request needs, or `None` if the path is not one Wagon
/// serves -- which is refused, because guessing is how a new route ships
/// unguarded.
pub fn required(method: &str, path: &str) -> Option<Required> {
    let parts: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(decode)
        .collect();
    let p: Vec<&str> = parts.iter().map(String::as_str).collect();
    let m = method.to_ascii_uppercase();
    // Wagon serves these and nothing else. Refusing the rest here means a
    // method the router has no handler for never reaches the arms below,
    // where most paths answer the same whatever the verb. TRACE in
    // particular should not be reflected on by anything.
    if !matches!(m.as_str(), "GET" | "HEAD" | "POST" | "PUT" | "DELETE") {
        return None;
    }
    let act = |a: Action| Some(Required::Action(a));

    match p.as_slice() {
        // -------------------------------------------------- probes, metrics
        ["healthz"] | ["readyz"] => Some(Required::Nothing),
        // What this server is. Free for the same reason the probes are: a
        // client reads it to decide which requests to send, which includes
        // deciding how to authenticate, so requiring authentication first is
        // a circle. It names no index and discloses nothing a release note
        // does not.
        ["v1"] => Some(Required::Nothing),
        ["metrics"] | ["openapi.yaml"] => act(Action::Monitor),

        // ------------------------------------------------- the native v1 API
        // Listing index names tells a caller what exists, which is why it is
        // not free.
        ["v1", "indices"] => act(Action::Monitor),
        ["v1", "indices", i] => match m.as_str() {
            "PUT" | "DELETE" => act(Action::Manage(i.to_string())),
            "GET" => act(Action::Read(i.to_string())),
            _ => None,
        },
        ["v1", "indices", i, "_doc"]
        | ["v1", "indices", i, "_update"]
        | ["v1", "indices", i, "_counters"]
        | ["v1", "indices", i, "_bulk"]
        | ["v1", "indices", i, "_refresh"] => act(Action::Write(i.to_string())),
        ["v1", "indices", i, "_doc", _id] => match m.as_str() {
            "GET" => act(Action::Read(i.to_string())),
            "DELETE" => act(Action::Write(i.to_string())),
            _ => None,
        },
        // Reading a document's counters is reading that document. Counters
        // are a document's likes, views and viewer ids, so a grant that does
        // not cover reading the document must not cover reading them either:
        // the same `Read` as `_doc`, and nothing weaker.
        ["v1", "indices", i, "_counters", _id] => match m.as_str() {
            "GET" => act(Action::Read(i.to_string())),
            _ => None,
        },
        ["v1", "indices", i, "_search"]
        | ["v1", "indices", i, "_count"]
        | ["v1", "indices", i, "_analyze"]
        | ["v1", "indices", i, "_suggest"]
        | ["v1", "indices", i, "_explain"]
        | ["v1", "indices", i, "_mget"] => act(Action::Read(i.to_string())),

        // Named queries. Listing them names indices, so it is Monitor.
        // Defining or deleting one changes what the server will run for
        // everybody, which is an administrative act. Running one reads
        // whichever index the stored query names -- not knowable from the
        // path, so it needs the grant that covers any of them.
        ["v1", "q"] => act(Action::Monitor),
        ["v1", "q", _] => match m.as_str() {
            "PUT" | "DELETE" => act(Action::Administer),
            "GET" => act(Action::ReadAny),
            _ => None,
        },

        // ------------------------------------------------------- operations
        ["v1", "_logging"] | ["v1", "_cluster", "role"] => act(Action::Administer),
        ["v1", "_snapshot"]
        | ["v1", "_snapshot", _]
        | ["v1", "_snapshot", _, _]
        | ["v1", "_snapshot", _, _, "_restore"]
        // Changing who leads a shard, and being told who leads one. Both
        // administer the cluster rather than touching an index's documents:
        // the second looks like an index route because of where it sits,
        // but what it changes is placement, and a role that may write to an
        // index must not thereby be able to move it.
        | ["v1", "_cluster", "promote"]
        | ["v1", "indices", _, "_schema"] => act(Action::Administer),

        // The `_cat` endpoints read the cluster, not any one index, so
        // they need the privilege that covers the cluster. A reader with
        // rights to one index must not be able to list every index there
        // is: what exists is itself worth keeping quiet.
        ["_cat", "health"] | ["_cat", "indices"] | ["_cat", "shards"] | ["_cat", "nodes"] => {
            act(Action::Administer)
        }

        // --------------------------------- the Elasticsearch-compatible API
        ["_cluster", "health"] => act(Action::Monitor),
        // Per-index health says whether an index exists and how it is doing,
        // so it asks for read on that index rather than cluster monitor.
        ["_cluster", "health", i] => act(Action::Read(i.to_string())),
        ["_alias"] | ["_alias", _] => act(Action::Monitor),
        ["_aliases"] => act(Action::ManageAny),
        // An index template decides the shape of every index yet to be born
        // under its pattern, including ones nobody has named. Reading one is
        // administrative for the same reason: it describes indices the
        // caller may hold no grant over.
        // A component template is a piece of one, and changing it changes
        // every template built on it.
        ["_index_template" | "_component_template"]
        | ["_index_template" | "_component_template", _] => act(Action::Administer),
        ["_bulk"] => act(Action::WriteAny),
        // `_mget` is the same shape, a document at a time.
        // `_msearch` is `_search` in bulk: its header lines each name their
        // own index, so the path cannot say which indices it reads.
        ["_msearch"] | ["_mget"] => act(Action::ReadAny),
        // Both indices are in the body. This gate is the broad one; the
        // handler then checks Read on the source and Write on the
        // destination, because a caller who may write anywhere but not read
        // the source could otherwise copy it somewhere they can read.
        ["_reindex"] => act(Action::WriteAny),
        ["_search"] | ["_search", "scroll"] | ["_search", "scroll", _] => act(Action::ReadAny),

        // One node asking another during a scatter-gather. Reading an index
        // this way is reading that index: the same permission, checked the
        // same way, so a coordinator cannot launder a request past it.
        ["_internal", name, "_term_stats" | "_shard_search" | "_suggest"] => {
            act(Action::Read((*name).to_string()))
        }
        // Taking a primary's events is writing to the index, and is checked
        // as writing to it. A caller who may not write cannot make a node
        // accept documents by addressing the replication endpoint instead.
        ["_internal", name, "_replicate" | "_fields"]
        | ["_internal", name, "_copy", _, _]
        | ["_internal", name, "_copy", _, _, "_install"] => {
            act(Action::Write((*name).to_string()))
        }

        // ------------------------------------- the `/{index}/...` ES routes
        // A first segment starting with `_` is a reserved path, and every one
        // Wagon serves is matched above. Falling through to the index arms
        // would read `_nodes` as an index name and answer about an index
        // called `_nodes`, so stop here instead.
        [first, ..] if first.starts_with('_') => None,

        [i] => match m.as_str() {
            "PUT" | "DELETE" => act(Action::Manage(i.to_string())),
            "GET" | "HEAD" => act(Action::Read(i.to_string())),
            _ => None,
        },
        [_i, "_alias"] => act(Action::Monitor),
        [i, "_mapping"] | [i, "_mappings"] | [i, "_settings"] => match m.as_str() {
            "GET" => act(Action::Read(i.to_string())),
            "PUT" => act(Action::Manage(i.to_string())),
            _ => None,
        },
        [i, "_refresh"] | [i, "_flush"] | [i, "_bulk"] | [i, "_delete_by_query"] | [i, "_doc"] => {
            act(Action::Write(i.to_string()))
        }
        [i, "_search"] | [i, "_count"] => act(Action::Read(i.to_string())),
        // The path index is only a default here: a header line may name
        // another. This grant covers the path, and the handler checks every
        // index a line actually names -- see `authorize_index` in
        // wagon-api's es routes. The same is true of `[i, "_bulk"]` above.
        [i, "_msearch"] | [i, "_mget"] => act(Action::Read(i.to_string())),
        // A rollover creates an index and moves an alias onto it, which is
        // more than writing to the index named in the path: the caller who
        // may ship documents through an alias must not thereby be able to
        // create indices and redirect everyone else's writes.
        [_i, "_rollover"] | [_i, "_rollover", _] => act(Action::Administer),
        [i, "_doc", _id] => match m.as_str() {
            "GET" | "HEAD" => act(Action::Read(i.to_string())),
            "PUT" | "POST" | "DELETE" => act(Action::Write(i.to_string())),
            _ => None,
        },
        [i, "_update", _id] => act(Action::Write(i.to_string())),
        // `_create/{id}` writes, exactly as `_update/{id}` and `PUT _doc/{id}`
        // do. It refuses an id that is taken, but a refusal is still a write
        // attempt and must not be reachable with read-only rights.
        [i, "_create", _id] => act(Action::Write(i.to_string())),

        _ => None,
    }
}

/// Percent-decode one path segment, the way axum's `Path` extractor will.
/// A segment that is not valid UTF-8 once decoded is left as it was: it will
/// not match any index that exists, and the handler will refuse it too.
fn decode(seg: &str) -> String {
    percent_encoding::percent_decode_str(seg)
        .decode_utf8()
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| seg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(method: &str, path: &str) -> Required {
        required(method, path).unwrap_or_else(|| panic!("{method} {path} has no mapping"))
    }

    fn action(method: &str, path: &str) -> Action {
        match need(method, path) {
            Required::Action(a) => a,
            Required::Nothing => panic!("{method} {path} needs nothing"),
        }
    }

    #[test]
    fn probes_need_nothing() {
        assert_eq!(need("GET", "/healthz"), Required::Nothing);
        assert_eq!(need("GET", "/readyz"), Required::Nothing);
    }

    #[test]
    fn metrics_is_not_free() {
        assert_eq!(action("GET", "/metrics"), Action::Monitor);
    }

    #[test]
    fn reads_and_writes_are_told_apart() {
        assert_eq!(
            action("POST", "/posts/_search"),
            Action::Read("posts".into())
        );
        assert_eq!(
            action("GET", "/posts/_search"),
            Action::Read("posts".into())
        );
        assert_eq!(
            action("POST", "/posts/_bulk"),
            Action::Write("posts".into())
        );
        assert_eq!(
            action("POST", "/v1/indices/posts/_search"),
            Action::Read("posts".into())
        );
        assert_eq!(
            action("POST", "/v1/indices/posts/_bulk"),
            Action::Write("posts".into())
        );
    }

    #[test]
    fn the_same_path_needs_different_things_by_method() {
        // `_create/{id}` is a write even though it may refuse: reaching it
        // with read-only rights must not be possible.
        assert_eq!(
            action("PUT", "/posts/_create/1"),
            Action::Write("posts".into())
        );
        assert_eq!(
            action("POST", "/posts/_create/1"),
            Action::Write("posts".into())
        );
        assert_eq!(action("GET", "/posts/_doc/1"), Action::Read("posts".into()));
        assert_eq!(
            action("PUT", "/posts/_doc/1"),
            Action::Write("posts".into())
        );
        assert_eq!(
            action("DELETE", "/posts/_doc/1"),
            Action::Write("posts".into())
        );
        assert_eq!(action("GET", "/posts"), Action::Read("posts".into()));
        assert_eq!(action("DELETE", "/posts"), Action::Manage("posts".into()));
        assert_eq!(action("PUT", "/posts"), Action::Manage("posts".into()));
    }

    #[test]
    fn deleting_an_index_is_manage_not_write() {
        // The difference matters: a shipping pipeline holds write and must
        // not be able to drop the index it ships to.
        assert_eq!(action("DELETE", "/posts"), Action::Manage("posts".into()));
        assert_eq!(
            action("DELETE", "/v1/indices/posts"),
            Action::Manage("posts".into())
        );
    }

    #[test]
    fn cross_index_routes_need_the_any_grant() {
        assert_eq!(action("POST", "/_search"), Action::ReadAny);
        assert_eq!(action("POST", "/_bulk"), Action::WriteAny);
        assert_eq!(action("POST", "/_aliases"), Action::ManageAny);
        assert_eq!(action("POST", "/_search/scroll"), Action::ReadAny);
        assert_eq!(action("DELETE", "/_search/scroll/abc"), Action::ReadAny);
    }

    #[test]
    fn operations_need_administer() {
        assert_eq!(action("PUT", "/v1/_logging"), Action::Administer);
        assert_eq!(action("PUT", "/v1/_cluster/role"), Action::Administer);
        assert_eq!(action("POST", "/v1/_snapshot"), Action::Administer);
        assert_eq!(action("PUT", "/v1/_snapshot/repo"), Action::Administer);
        assert_eq!(
            action("PUT", "/v1/_snapshot/repo/backup"),
            Action::Administer
        );
        for path in [
            "/_cat/health",
            "/_cat/indices",
            "/_cat/shards",
            "/_cat/nodes",
        ] {
            assert_eq!(action("GET", path), Action::Administer, "{path}");
        }
        // Restoring makes an index out of a backup, which is as much power
        // as anything on this server has.
        assert_eq!(
            action("POST", "/v1/_snapshot/repo/backup/_restore"),
            Action::Administer
        );
    }

    #[test]
    fn an_unknown_path_is_refused_rather_than_allowed() {
        assert_eq!(required("GET", "/nope/nope/nope/nope"), None);
        assert_eq!(required("POST", "/"), None);
    }

    #[test]
    fn a_method_wagon_does_not_serve_is_refused() {
        for m in ["TRACE", "OPTIONS", "PATCH", "CONNECT"] {
            assert_eq!(required(m, "/posts/_search"), None, "{m}");
            assert_eq!(required(m, "/healthz"), None, "{m}");
        }
    }

    #[test]
    fn a_reserved_path_is_never_read_as_an_index_name() {
        // Were these to fall through to the `[i]` arm, a caller granted an
        // index literally named `_nodes` would reach a cluster route.
        assert_eq!(required("GET", "/_nodes"), None);
        assert_eq!(required("GET", "/_cluster/settings"), None);
        // `_reindex` is served now, and the point still holds: it resolves
        // to a cluster-wide grant, not to a read of an index called
        // `_reindex`.
        assert_eq!(
            required("POST", "/_reindex"),
            Some(Required::Action(Action::WriteAny))
        );
        // A `_cat` endpoint Wagon does not serve is still not an index.
        assert_eq!(required("GET", "/_cat/allocation"), None);
        // A template path Wagon does not serve is not an index either, and
        // the one it does serve is not a read of an index called
        // `_index_template`.
        assert_eq!(required("GET", "/_index_templates"), None);
        assert_eq!(required("GET", "/_component_templates"), None);
        assert_eq!(
            required("PUT", "/_index_template/logs"),
            Some(Required::Action(Action::Administer))
        );
        // And one it does serve is a cluster route, not a read of an index
        // called `_cat`, which is the thing this test is about.
        assert_eq!(
            required("GET", "/_cat/indices"),
            Some(Required::Action(Action::Administer))
        );
    }

    #[test]
    fn a_percent_encoded_index_decodes_to_the_name_the_handler_will_see() {
        // Axum decodes before the handler. If this did not, the check and the
        // handler would be talking about different indices.
        assert_eq!(
            action("POST", "/my%20index/_search"),
            Action::Read("my index".into())
        );
        assert_eq!(
            action("POST", "/caf%C3%A9/_search"),
            Action::Read("café".into())
        );
    }

    #[test]
    fn an_encoded_slash_does_not_invent_a_path() {
        // `%2F` decodes to `/` inside one segment. It must not turn
        // `/a%2F_search` into the two-segment route `/a/_search`: the result
        // is one index whose name contains a slash, which exists nowhere, and
        // the request is refused by the engine rather than mis-routed here.
        assert_eq!(
            action("GET", "/a%2F_search"),
            Action::Read("a/_search".into())
        );
    }

    #[test]
    fn mappings_read_and_write_split_by_method() {
        assert_eq!(
            action("GET", "/posts/_mapping"),
            Action::Read("posts".into())
        );
        assert_eq!(
            action("PUT", "/posts/_mapping"),
            Action::Manage("posts".into())
        );
        assert_eq!(
            action("PUT", "/posts/_settings"),
            Action::Manage("posts".into())
        );
    }

    #[test]
    fn running_a_stored_query_needs_the_any_read_grant() {
        // The stored query names its own index; the path does not.
        assert_eq!(action("GET", "/v1/q/top-posts"), Action::ReadAny);
        assert_eq!(action("PUT", "/v1/q/top-posts"), Action::Administer);
    }

    #[test]
    fn refresh_counts_as_a_write() {
        assert_eq!(
            action("POST", "/posts/_refresh"),
            Action::Write("posts".into())
        );
        assert_eq!(
            action("POST", "/posts/_flush"),
            Action::Write("posts".into())
        );
    }

    #[test]
    fn templates_and_rollover_are_administrative() {
        // A template governs indices that do not exist yet, and a rollover
        // creates one and moves an alias onto it. Neither is covered by a
        // grant to write to the index in the path, which is the mistake this
        // test exists to catch.
        for path in [
            "/_index_template",
            "/_index_template/logs",
            "/_component_template",
            "/_component_template/logs",
        ] {
            for m in ["GET", "PUT", "DELETE"] {
                assert_eq!(action(m, path), Action::Administer, "{m} {path}");
            }
        }
        assert_eq!(action("POST", "/logs/_rollover"), Action::Administer);
        assert_eq!(
            action("POST", "/logs/_rollover/logs-000002"),
            Action::Administer
        );
        assert_ne!(
            action("POST", "/logs/_rollover"),
            Action::Write("logs".into())
        );
    }

    #[test]
    fn delete_by_query_is_a_write() {
        assert_eq!(
            action("POST", "/posts/_delete_by_query"),
            Action::Write("posts".into())
        );
    }
}
