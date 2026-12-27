//! Speaking Elasticsearch, so that a client written for it can talk to Wagon.
//!
//! Wagon has its own query language and is not apologetic about it: every node
//! carries a `"type"`, which makes the AST unambiguous to parse, to validate and
//! to give errors about. But almost everything that already talks to a search
//! engine talks Elasticsearch -- client libraries, framework integrations, the
//! tooling people already have -- and asking all of it to be rewritten before
//! Wagon can be tried is asking too much.
//!
//! So this crate translates. It takes an Elasticsearch request, turns it into the
//! Wagon equivalent, and turns the answer back into the shape an Elasticsearch
//! client expects to read. Nothing in the engine knows this crate exists.
//!
//! **What it will not do is guess.** Every clause it does not implement is
//! refused by name, with what it would take to express the same thing in Wagon's
//! own language where there is a way. A translation layer that silently drops a
//! filter it did not recognise returns the wrong documents and looks like it
//! worked, which is the single worst thing a search engine can do.

pub mod bulk;
pub mod coerce;
pub mod datemath;
pub mod dynamic;
pub mod functions;
pub mod query;
pub mod response;
pub mod search;
pub mod suggest;

#[cfg(test)]
mod query_tests;

pub use query::translate_query;
pub use search::translate_search;
