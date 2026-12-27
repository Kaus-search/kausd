//! A bounded sketch for percentiles.
//!
//! Every other metric aggregation here is exact. `cardinality` is exact
//! because Wagon holds the whole dataset locally and there was no reason to
//! approximate; the same argument does not carry to percentiles, because an
//! exact percentile needs every value kept until the end. At a hundred
//! million documents that is 800 MB of `f64` for one aggregation, which is
//! precisely the unbounded growth this engine exists to avoid. So this one
//! approximates, and the error is a published number rather than a shrug.
//!
//! # How
//!
//! Values are bucketed on a log-linear scale: each power of two is split into
//! `2^PRECISION_BITS` equal parts. A bucket's width is therefore proportional
//! to the values in it, which is the right model for the data percentiles are
//! usually asked about -- latencies, sizes, durations -- where being 1% out on
//! a 10-second reading matters as much as being 1% out on a 10-millisecond one.
//!
//! **The guarantee: a reported percentile is within 0.4% of the true value.**
//! Not within 0.4% of the right *rank* -- the rank is exact, because every
//! value is counted. It is the value that is rounded, to the middle of the
//! bucket it fell in.
//!
//! Buckets are held sparsely, so the memory is the number of distinct buckets
//! the data actually touched -- a few hundred for most real distributions --
//! and never more than [`MAX_BUCKETS`], whatever the data does.

use std::collections::HashMap;

/// Sub-buckets per power of two. 8 bits is 256 parts, so the widest a bucket
/// can be is 1/256 of its own magnitude, and reporting its midpoint is at
/// worst half that out.
const PRECISION_BITS: u32 = 8;

/// The worst relative error of a reported value, from the above.
pub const RELATIVE_ERROR: f64 = 1.0 / (2.0 * (1u32 << PRECISION_BITS) as f64);

/// Smallest and largest exponents given their own buckets. Outside this the
/// value is clamped into the end bucket, which is why the range is wide: 2^-30
/// is a nanosecond in seconds, 2^62 is past any byte count in use.
const MIN_EXP: i32 = -30;
const MAX_EXP: i32 = 62;

/// The most buckets one sketch can hold, reached only by data spanning the
/// whole range. The bound is what makes the memory sayable in advance.
pub const MAX_BUCKETS: usize = ((MAX_EXP - MIN_EXP) as usize + 1) << PRECISION_BITS;

/// Counts of values, bucketed by magnitude.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Percentiles {
    /// Buckets for values above zero, and below zero by magnitude.
    pos: HashMap<u32, u64>,
    neg: HashMap<u32, u64>,
    zeros: u64,
    nan: u64,
    total: u64,
}

/// Which bucket a positive, finite, non-zero value belongs to.
fn index_of(v: f64) -> u32 {
    let exp = v.log2().floor();
    let exp = (exp as i32).clamp(MIN_EXP, MAX_EXP);
    // The mantissa in `[1, 2)`, split into `2^PRECISION_BITS` parts.
    let frac = v / (exp as f64).exp2() - 1.0;
    let part = (frac * (1u32 << PRECISION_BITS) as f64) as u32;
    let part = part.min((1 << PRECISION_BITS) - 1);
    (((exp - MIN_EXP) as u32) << PRECISION_BITS) | part
}

/// The middle of the bucket, which is the value reported for anything in it.
fn value_of(i: u32) -> f64 {
    let exp = (i >> PRECISION_BITS) as i32 + MIN_EXP;
    let part = (i & ((1 << PRECISION_BITS) - 1)) as f64;
    let step = 1.0 / (1u32 << PRECISION_BITS) as f64;
    // Midpoint, so the error is half a bucket either way rather than a whole
    // bucket in one direction.
    (1.0 + (part + 0.5) * step) * (exp as f64).exp2()
}

impl Percentiles {
    #[inline]
    pub fn push(&mut self, v: f64) {
        if v.is_nan() {
            // Counted, never ranked: a NaN has no place in an order, and
            // dropping it silently would make `count` disagree with `stats`.
            self.nan += 1;
            return;
        }
        self.total += 1;
        if v == 0.0 {
            self.zeros += 1;
        } else if v > 0.0 {
            *self.pos.entry(index_of(v)).or_insert(0) += 1;
        } else {
            *self.neg.entry(index_of(-v)).or_insert(0) += 1;
        }
    }

    pub fn merge(&mut self, other: &Percentiles) {
        for (k, n) in &other.pos {
            *self.pos.entry(*k).or_insert(0) += n;
        }
        for (k, n) in &other.neg {
            *self.neg.entry(*k).or_insert(0) += n;
        }
        self.zeros += other.zeros;
        self.nan += other.nan;
        self.total += other.total;
    }

    pub fn count(&self) -> u64 {
        self.total
    }

    /// The value at `p` percent, or `None` when nothing was counted.
    ///
    /// `p` is clamped to `0..=100`. The rank is exact; the value is the
    /// midpoint of the bucket that rank fell in.
    pub fn percentile(&self, p: f64) -> Option<f64> {
        if self.total == 0 {
            return None;
        }
        let p = p.clamp(0.0, 100.0);
        // Nearest-rank: the smallest value whose cumulative count reaches p%.
        // `ceil` rather than `round` so that p=0 asks for rank 1, the minimum,
        // and p=100 asks for the last.
        let want = ((p / 100.0) * self.total as f64).ceil().max(1.0) as u64;

        let mut seen = 0u64;
        // Negatives first, from the most negative: that is ascending order.
        let mut neg: Vec<&u32> = self.neg.keys().collect();
        neg.sort_unstable_by(|a, b| b.cmp(a));
        for i in neg {
            seen += self.neg[i];
            if seen >= want {
                return Some(-value_of(*i));
            }
        }
        seen += self.zeros;
        if seen >= want {
            return Some(0.0);
        }
        let mut pos: Vec<&u32> = self.pos.keys().collect();
        pos.sort_unstable();
        let last = pos.last().copied();
        for i in pos {
            seen += self.pos[i];
            if seen >= want {
                return Some(value_of(*i));
            }
        }
        // Rounding in `want` can leave it one past the end; the last value is
        // the answer for any rank at or past the total.
        last.map(|i| value_of(*i))
    }

    /// The percentage of values at or below `v`, or `None` when nothing was
    /// counted.
    ///
    /// Values sharing `v`'s bucket are counted as at or below it, since the
    /// sketch cannot tell which side of it they are on.
    pub fn rank(&self, v: f64) -> Option<f64> {
        if self.total == 0 || v.is_nan() {
            return None;
        }
        let count = |of: &HashMap<u32, u64>, keep: &dyn Fn(u32) -> bool| -> u64 {
            of.iter().filter(|(i, _)| keep(**i)).map(|(_, n)| n).sum()
        };
        let below = if v < 0.0 {
            let at = index_of(-v);
            count(&self.neg, &|i| i >= at)
        } else {
            let negative = count(&self.neg, &|_| true) + self.zeros;
            if v == 0.0 {
                negative
            } else {
                let at = index_of(v);
                negative + count(&self.pos, &|i| i <= at)
            }
        };
        Some(below as f64 / self.total as f64 * 100.0)
    }

    /// A percentile answer, keyed as Elasticsearch keys one. A null means
    /// nothing was counted, which is a different fact from a zero.
    pub fn keyed(points: &[f64], of: impl Fn(f64) -> Option<f64>) -> serde_json::Value {
        let values: serde_json::Map<String, serde_json::Value> = points
            .iter()
            // `50.0` rather than `50`, and `99.99` in full: one decimal place
            // made 99.99 and 100 the same key, and one of them disappeared.
            .map(|p| (format!("{p:?}"), serde_json::json!(of(*p))))
            .collect();
        serde_json::json!({ "values": values })
    }

    /// Distinct buckets held. Bounded by [`MAX_BUCKETS`].
    pub fn buckets(&self) -> usize {
        self.pos.len() + self.neg.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(vals: impl IntoIterator<Item = f64>) -> Percentiles {
        let mut s = Percentiles::default();
        for v in vals {
            s.push(v);
        }
        s
    }

    /// Every reported value must be within the published error of the truth.
    fn within(got: f64, want: f64) -> bool {
        if want == 0.0 {
            got == 0.0
        } else {
            ((got - want) / want).abs() <= RELATIVE_ERROR
        }
    }

    #[test]
    fn nothing_counted_has_no_percentile() {
        assert_eq!(Percentiles::default().percentile(50.0), None);
    }

    #[test]
    fn one_value_is_every_percentile() {
        let s = of([42.0]);
        for p in [0.0, 1.0, 50.0, 99.0, 100.0] {
            assert!(within(s.percentile(p).unwrap(), 42.0), "p{p}");
        }
    }

    #[test]
    fn the_published_error_holds_for_every_value_in_range() {
        // The claim in the module docs, tested where it is made rather than
        // through a handful of sampled percentiles. An earlier version of this
        // test checked seven percentiles over one corpus and passed happily
        // when the bucket's lower bound was reported instead of its midpoint
        // -- an error of twice the published bound. Walking the mapping itself
        // leaves nowhere for that to hide.
        let mut worst = 0.0f64;
        let mut at = 0.0f64;
        for e in MIN_EXP..=MAX_EXP {
            let base = (e as f64).exp2();
            // Several points inside each octave, including hard against both
            // ends, because the ends are where a lopsided bucket shows.
            for k in 0..=64 {
                let v = base * (1.0 + k as f64 / 64.0 * 0.999_999);
                if !v.is_finite() || v == 0.0 {
                    continue;
                }
                let got = value_of(index_of(v));
                let err = ((got - v) / v).abs();
                if err > worst {
                    worst = err;
                    at = v;
                }
            }
        }
        assert!(
            worst <= RELATIVE_ERROR,
            "worst relative error {worst:.6} at {at}, over the published \
             {RELATIVE_ERROR:.6}"
        );
    }

    #[test]
    fn a_rank_is_the_share_of_values_at_or_below() {
        let s = of((-50..50).map(f64::from));
        assert_eq!(s.rank(-51.0), Some(0.0));
        assert_eq!(s.rank(-50.0), Some(1.0));
        assert_eq!(s.rank(-1.0), Some(50.0));
        assert_eq!(s.rank(0.0), Some(51.0));
        assert_eq!(s.rank(24.0), Some(75.0));
        assert_eq!(s.rank(1e300), Some(100.0));
        assert_eq!(Percentiles::default().rank(1.0), None);
    }

    #[test]
    fn close_percentiles_keep_keys_of_their_own() {
        let v = Percentiles::keyed(&[50.0, 99.99, 100.0], Some);
        assert_eq!(
            v,
            serde_json::json!({"values": {"50.0": 50.0, "99.99": 99.99, "100.0": 100.0}})
        );
    }

    #[test]
    fn percentiles_over_a_wide_corpus_stay_inside_the_bound() {
        let vals: Vec<f64> = (1..=10_000).map(|i| i as f64).collect();
        let s = of(vals.clone());
        // Every tenth of a percent, not a handful of round numbers.
        for i in 0..=1000 {
            let p = i as f64 / 10.0;
            let rank = ((p / 100.0 * 10_000.0_f64).ceil().max(1.0) as usize - 1).min(9_999);
            let want = vals[rank];
            let got = s.percentile(p).unwrap();
            assert!(
                within(got, want),
                "p{p}: got {got}, want {want}, off by {:.4}%",
                ((got - want) / want).abs() * 100.0
            );
        }
    }

    #[test]
    fn negative_values_rank_below_zero_and_positives() {
        let s = of([-100.0, -1.0, 0.0, 1.0, 100.0]);
        assert!(
            s.percentile(0.0).unwrap() < -50.0,
            "min is the most negative"
        );
        assert_eq!(s.percentile(60.0).unwrap(), 0.0);
        assert!(
            s.percentile(100.0).unwrap() > 50.0,
            "max is the most positive"
        );
    }

    #[test]
    fn a_sketch_merged_matches_one_filled_in_order() {
        // Segments are counted separately and merged, so the two must agree.
        let all: Vec<f64> = (1..=1_000).map(|i| i as f64).collect();
        let whole = of(all.clone());
        let mut a = of(all[..500].iter().copied());
        a.merge(&of(all[500..].iter().copied()));
        for p in [10.0, 50.0, 90.0, 99.0] {
            assert_eq!(a.percentile(p), whole.percentile(p), "p{p}");
        }
    }

    #[test]
    fn merging_is_order_independent() {
        let x = of([1.0, 2.0, 3.0]);
        let y = of([400.0, 500.0]);
        let mut forwards = x.clone();
        forwards.merge(&y);
        let mut backwards = y.clone();
        backwards.merge(&x);
        for p in [0.0, 50.0, 100.0] {
            assert_eq!(forwards.percentile(p), backwards.percentile(p), "p{p}");
        }
    }

    #[test]
    fn a_nan_is_counted_but_never_ranked() {
        let s = of([1.0, f64::NAN, 3.0]);
        // Two rankable values, so the median is one of them and not NaN.
        assert_eq!(s.count(), 2);
        assert!(s.percentile(50.0).unwrap().is_finite());
    }

    #[test]
    fn memory_is_bounded_by_the_data_not_the_count() {
        // Ten million values over a narrow range must not hold ten million
        // buckets -- that is the whole point of the sketch.
        let mut s = Percentiles::default();
        for i in 0..100_000 {
            s.push(100.0 + (i % 1000) as f64 / 1000.0);
        }
        assert!(s.buckets() < 100, "held {} buckets", s.buckets());
        assert!(s.buckets() <= MAX_BUCKETS);
    }

    #[test]
    fn extreme_values_are_clamped_rather_than_panicking() {
        let s = of([f64::MIN_POSITIVE, 1e300, -1e300, f64::MAX]);
        assert!(s.percentile(0.0).unwrap() < 0.0);
        assert!(s.percentile(100.0).unwrap() > 0.0);
    }

    #[test]
    fn p0_is_the_minimum_and_p100_the_maximum() {
        let s = of([5.0, 1.0, 9.0, 3.0]);
        assert!(within(s.percentile(0.0).unwrap(), 1.0));
        assert!(within(s.percentile(100.0).unwrap(), 9.0));
    }
}
