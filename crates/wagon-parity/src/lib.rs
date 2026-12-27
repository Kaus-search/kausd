//! `wagon-parity` — the differential and benchmark harness.
//!
//! It brings up Wagon and OpenSearch, loads the same corpus into both, runs
//! every query shape they both support, and reports where they agree, where
//! they do not, and what each one costs.
//!
//! The crate is split so the parts that decide what "agreement" means are
//! testable without either engine running:
//!
//! - [`metrics`] — overlap@k, Kendall tau, NDCG, percentiles. Unit-tested
//!   against hand-computed values.
//! - [`corpus`] — the seeded synthetic corpus, the Wagon schema, and the
//!   OpenSearch mapping derived from that schema.
//! - [`suite`] — the query cases, written twice, plus the probe terms drawn
//!   from whichever corpus is loaded.
//! - [`compare`] — one case's two results, and whether it passed.
//! - [`thresholds`] — the pass/fail rules, as data.
//! - [`engines`] — the HTTP clients and process/container management.
//! - [`run`] — orchestration.
//! - [`report`] — `docs/benchmarks.md`.
//! - [`env`] — what the benchmark ran on.

pub mod compare;
pub mod corpus;
pub mod engines;
pub mod env;
pub mod memory;
pub mod metrics;
pub mod report;
pub mod run;
pub mod suite;
pub mod thresholds;
