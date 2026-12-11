//! Driving one segment, with a deadline that can actually stop it.
//!
//! Tantivy's default `Collector::collect_segment` runs `Weight::for_each`, which
//! hands documents to the collector through a callback and offers no way back out:
//! a collector that has run out of time can only ignore the rest of the segment,
//! still paying for the postings walk. Every collector in this crate overrides
//! `collect_segment` to call [`drive_segment`] instead, which owns the scorer loop
//! and simply breaks.

use crate::deadline::{Deadline, Ticker};
use tantivy::collector::SegmentCollector;
use tantivy::query::Weight;
use tantivy::{DocSet, SegmentReader, TERMINATED};

/// Feed every matching document of one segment to `child`, stopping at the deadline.
///
/// Returns true if the deadline cut this segment short.
pub fn drive_segment<C: SegmentCollector>(
    child: &mut C,
    weight: &dyn Weight,
    reader: &SegmentReader,
    deadline: &Deadline,
    with_scoring: bool,
) -> tantivy::Result<bool> {
    // A segment started after the deadline has already passed contributes nothing,
    // and opening its scorer is not free.
    if deadline.is_expired() {
        return Ok(true);
    }

    let mut scorer = weight.scorer(reader, 1.0)?;
    let alive = reader.alive_bitset();
    let mut ticker = Ticker::new(deadline);
    let mut doc = scorer.doc();
    while doc != TERMINATED {
        let live = alive.map(|bits| bits.is_alive(doc)).unwrap_or(true);
        if live {
            let score = if with_scoring { scorer.score() } else { 0.0 };
            child.collect(doc, score);
            if ticker.tick(deadline) {
                return Ok(true);
            }
        }
        doc = scorer.advance();
    }
    Ok(false)
}
