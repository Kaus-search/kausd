//! The hot path must not allocate.
//!
//! A query evaluates its ranking expression once per candidate document; an
//! allocation there is paid millions of times a second. This test installs a
//! counting allocator and pins the claim made in the crate docs.

mod common;

use common::MockCtx;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use wagon_core::Value;
use wagon_expr::Expr;

// The counter is thread-local: the test harness runs test functions in parallel
// threads, so a global counter would see every other test's allocations too.
thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// `try_with` because thread-local state is gone during thread teardown, and an
/// allocator must never panic.
fn bump() {
    let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
}

fn count() -> usize {
    ALLOCS.try_with(Cell::get).unwrap_or(0)
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Run `f` and report how many allocations it made on this thread.
fn allocations(f: impl FnOnce()) -> usize {
    let before = count();
    f();
    count() - before
}

fn ctx() -> MockCtx {
    MockCtx::new()
        .field("price", Value::F64(9.5))
        .field("lang", Value::Str("en".into()))
        .counter("likes", Value::I64(120))
        .param("boost", Value::F64(1.5))
        .score(2.0)
        .now(1_700_000_000_000)
}

#[test]
fn numeric_evaluation_allocates_nothing_per_document() {
    let ctx = ctx();
    for src in [
        r#"field("price") * 2 + counter("likes")"#,
        r#"score() * param("boost")"#,
        r#"field("price") > 5 && counter("likes") >= 100"#,
        r#"saturation(counter("likes"), 50.0) * 3 + linear(score())"#,
        r#"sigmoid(counter("likes"), 10, 2) + log_feature(counter("likes"), 1)"#,
        r#"now() - field("price") < 86400000 ? score() * 2 : score()"#,
        r#"coalesce(counter("missing"), 0) + 1"#,
        r#"min(counter("likes"), 1000) + max(1, 2, 3, 4, score())"#,
        // A folded literal array is borrowed, not rebuilt, per document.
        r#"contains([1, 2, 3], counter("likes"))"#,
        r#"any([1, 2, 3], counter("likes")) ? 1 : 0"#,
        r#"sum([1, 2, 3]) + size([1, 2])"#,
    ] {
        let e = Expr::compile(src).unwrap();
        // Warm up once: the first call touches nothing lazy, but be explicit.
        let _ = e.eval_score(&ctx);
        let n = allocations(|| {
            for _ in 0..64 {
                std::hint::black_box(e.eval_score(&ctx));
            }
        });
        assert_eq!(n, 0, "`{src}` allocated {n} times over 64 documents");
    }
}

#[test]
fn comparing_against_a_string_literal_allocates_nothing() {
    // The literal lives in the AST and is borrowed through `Cow`; the only
    // allocation in sight would be the context's own clone of the field value.
    let ctx = ctx();
    let e = Expr::compile(r#"field("lang") == "en""#).unwrap();
    let _ = e.eval_bool(&ctx);
    let n = allocations(|| {
        for _ in 0..64 {
            std::hint::black_box(e.eval_bool(&ctx));
        }
    });
    // 64 documents, one `String` clone each from the mock context's `field()`.
    assert!(n <= 64, "expected at most one clone per document, got {n}");
}

#[test]
fn a_dynamic_array_literal_is_the_documented_exception() {
    // `[expr, expr]` has to build a Vec per document. This is the only common
    // construct that allocates, and the crate docs say so.
    let ctx = ctx();
    let e = Expr::compile(r#"size([counter("likes"), 2])"#).unwrap();
    let _ = e.eval_score(&ctx);
    let n = allocations(|| {
        for _ in 0..64 {
            std::hint::black_box(e.eval_score(&ctx));
        }
    });
    assert!(n > 0, "expected the array build to allocate");
}
