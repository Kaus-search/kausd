## What this changes, and why

<!-- The reasoning, not just the diff. Why this way and not another way is
     the part a reader cannot reconstruct later. -->

## How it was verified

<!-- Which tests, and what you did to convince yourself they would fail if
     the change were wrong. Breaking your own fix on purpose and watching the
     test go red is the quickest way to find out you have written a test that
     passes either way. -->

- [ ] `cargo fmt --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test --all`
- [ ] If it touches the operator: the same three in `operator/`
- [ ] Documentation updated, if this changes what the documentation claims

## Anything you are unsure about

<!-- Say so here. An honest "I could not work out whether X" gets a better
     review than silence. -->
