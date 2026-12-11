# Contributing to Kaus

## The shape of the project

`crates/kaus-core` is the contract. Every other crate depends on it, and nothing else
may define a type that belongs there. Changing it affects everything, so a change to
core needs an ADR in `docs/adr/` explaining why.

`SPEC.md` is the source of truth for behaviour. If the code and the spec disagree, one
of them is a bug — say which in your pull request.

## Before you open a pull request

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all
```

All three are enforced in CI. Warnings are errors here, deliberately.

## What a change needs

- **Tests.** New behaviour comes with tests that would fail without it. Pure logic
  (the expression language, update operations, scoring) also gets property tests.
- **Honest documentation.** If something is partially implemented, say so in the doc
  comment. A doc comment describing behaviour that does not exist is worse than none.
- **No benchmarks in prose.** Do not write performance claims into docs without a
  reproducible benchmark behind them.

## Things that will get a change rejected

- Reindexing a document to update a counter. The counter store exists precisely to
  avoid this; see SPEC.md non-negotiable 3.
- Introducing dynamic mapping, or inferring a field's type from data.
- A second writer for an index, or any locking scheme that implies one.
- Panicking on user input. Malformed queries, expressions and patterns return
  `KausError`, always.
- Adding a dependency without saying in the pull request why it is worth the
  supply-chain and compile-time cost.

## Performance-sensitive paths

Two loops run once per candidate document per query: expression evaluation and
fast-field/counter reads. Changes there need a benchmark, not an argument. Opening a
fast-field reader per document instead of per segment is the classic mistake.

## Commits

Explain why in the body, not just what. The diff already says what.
