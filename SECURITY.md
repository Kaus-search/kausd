# Security

## Current state, stated plainly

Kaus v0.1 has **no authentication and no authorization**. Every endpoint is open to
anyone who can reach the port, including index creation and deletion. Run it on a
trusted network only, behind something that does authenticate.

This is a gap, not a design position. It is listed in the README's "not built yet"
section and will change before any release described as production-ready.

## Reporting a vulnerability

Open a draft security advisory on the repository, or a regular issue if the problem is
already public. Please do not open a public issue describing an unpatched exploit.

Include what you did, what happened, and what you expected. A failing test or a `curl`
that reproduces it is the fastest route to a fix.

## Areas worth attacking

If you are looking for somewhere to start, these take untrusted input:

- The expression language parser (`kaus-expr`) — deeply nested or malformed source
  must return an error, never overflow the stack or panic.
- Regexp and wildcard patterns (`kaus-query`) — user patterns must not hang the server
  or escape into unintended regex semantics.
- The query DSL deserializer — malformed JSON and extreme values must be rejected
  cleanly.
- The write-ahead log reader (`kaus-ingest`) — a truncated or corrupted log must be
  detected, not silently applied.

Resource exhaustion through expensive-but-valid queries is a known limitation: there is
no query cost limiter yet.
