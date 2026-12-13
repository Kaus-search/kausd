# Security

## Current state, stated plainly

**With `--auth-file`, every request must carry credentials that some role permits.**
Users authenticate with a password hashed using argon2id; services use API keys,
hashed with SHA-256 because a key is already high-entropy and argon2 on every request
would only buy latency. Roles grant read, write, manage or administer, per index or
across the cluster. The health probes answer either way, because a probe cannot
present credentials and a 401 there takes the pod down.

**Without `--auth-file`, every endpoint is open to anyone who can reach the port**,
including index creation and deletion. That is still the default, so that `docker run`
gives a working engine; it is not a configuration to leave in place. `--anonymous-role`
sits between the two, giving unauthenticated callers a named role — the usual use is a
read-only one for a dashboard that cannot hold a secret.

`--tls-cert` and `--tls-key` serve HTTPS directly. Without them Kaus speaks plain HTTP
and the credentials above cross the network in the clear, which is worse than no
credentials at all if the network is not trusted.

### What is not there

- No document-level or field-level security. A role that can read an index can read
  every document and every field in it.
- No mTLS and no OIDC. Credentials are a password or an API key, nothing else.
- No audit log. Authentication failures are logged at `warn` with the name attempted
  and the peer address, and counted in `kaus_auth_failures_total`, which is enough to
  alert on a brute-force attempt and not enough to reconstruct who read what.
- Credentials are read once at startup. Changing them means restarting the node.
- The internal endpoints nodes use to talk to each other check the caller's own
  credentials, not the fact that a node sent the request, so a coordinator can never
  grant more than the caller had. But nothing authenticates the *node*: anything that
  can reach the port and hold a valid credential can pose as a peer.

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

Resource exhaustion through expensive-but-valid queries is bounded rather than solved.
A request is checked before it runs against limits on result window, clause count,
query depth, term count, aggregation buckets, inner hits, pattern length and sort keys,
and refused with a 400 rather than attempted; `--rate-limit-rps` caps how often one
principal may ask. What none of that bounds is a query that is within every limit and
still expensive, so a caller who is permitted to search can still make a node work
hard. Finding one that is cheap to send and dear to answer is worth reporting.

Password verification is itself a target: argon2id is slow on purpose, which makes a
flood of distinct wrong passwords an efficient way to use up every core. Kaus caps how
many verify at once and answers 429 beyond that, and caches a verification for 60
seconds so a legitimate caller never reaches the cap. A way around either is worth
reporting.
