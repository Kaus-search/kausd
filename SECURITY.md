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

`--tls-cert` and `--tls-key` serve HTTPS directly. Without them Wagon speaks plain HTTP
and the credentials above cross the network in the clear, which is worse than no
credentials at all if the network is not trusted.

**`--tls-client-ca` adds mTLS.** With a PEM bundle of the authorities allowed to issue
client certificates, the TLS handshake refuses any client whose certificate none of them
signed, before a byte of HTTP is read. `--tls-client-auth optional` verifies a
certificate when one is offered and still admits a client with none, which is for
rolling the change out across a fleet and is not a boundary on its own. Without the
flag there is no client authentication at all, which is the default and what every
earlier release did.

**Credentials reload on SIGHUP.** `kill -HUP` re-reads `--auth-file`, validates it
whole, and swaps it in atomically, so rotating or withdrawing a credential does not
mean restarting the node. The verification cache is emptied at the same moment, so a
changed password or a withdrawn role takes effect immediately instead of at the end of
the cache's 60 seconds. A file that does not parse, that defines nothing that could
authenticate, or that no longer defines a role named by `--anonymous-role` is rejected
whole: the node logs at `error` and keeps serving the credentials it already had. There
is no state in which a reload leaves the node with no credentials or refusing
everybody.

Emptying the cache has a cost worth planning for: every request arriving just after a
reload has to go back through argon2, which is deliberately slow, and the cap on
concurrent verifications sheds the excess as `429 busy` with a `Retry-After`. On a busy
node a reload is therefore a brief burst of retries rather than a free operation. No
valid credential is ever refused *as invalid* — the refusal is "try again", and clients
that honour `Retry-After` ride it out. Invalidating only the entries whose credential
actually changed would remove the burst, and is the obvious improvement here; it is not
done, because clearing everything is the version that cannot be subtly wrong.

**`--audit-log` records every authorization decision**: one JSON line per decision with
the principal, its kind, the privilege, the index, allow or deny, the reason for a
refusal and the time. To a file of its own, or to stdout with `-`. It is deliberately
not the ordinary log, because `--log-level` and `PUT /v1/_logging` change what that log
emits at runtime and from a request. No credential is ever written to it: a failed
basic-auth attempt records the username, and a failed API key records only the word
`apikey` — not a prefix of the key, because a key mistyped into the password field is
somebody's live key.

### What is not there

- No document-level or field-level security. A role that can read an index can read
  every document and every field in it.
- No OIDC, and a client certificate does not map to a user. mTLS gates the connection;
  the identity is still the password or API key in the `Authorization` header. Mapping
  a certificate subject onto an identity is not implemented. Two things stand in the
  way and both are worth saying: the identity is built from the `Authorization` header
  in one middleware that the peer certificate never reaches, because the connection's
  service is created before the handshake runs; and the mapping itself needs a policy,
  since a private CA that can mint a certificate for any name must not thereby be able
  to mint users.
- The audit record does not carry the peer address, the HTTP method or the path. The
  audit hook sits at the authorization check, which is given the privilege and the
  index and not the request; the address is in the `warn` line an authentication
  failure already writes. Auditing also needs `--auth-file` — with no credentials file
  there is no identity to attribute a request to, and the flag is refused rather than
  writing a file that names nobody.
- Nothing watches the credentials file. A Kubernetes Secret that rotates is picked up
  by `kubectl exec -- kill -HUP 1`, or by a sidecar that watches the mount and signals;
  it is not picked up on its own.
- The audit file is opened once and never reopened. Rotation by truncation
  (`copytruncate`) works; rotation by rename does not, because the descriptor follows
  the rename. SIGHUP is taken by the credentials reload and does not reopen it. A
  deployment that rotates by rename wants `--audit-log -` and its log pipeline.
- The socket transport (`--socket-addr`, off by default) has **no TLS of its own**.
  It runs the same guard as HTTP, so authorization is the same and a request with no
  credentials is refused the same way -- but the credentials themselves cross the
  wire in the clear unless something else encrypts the path. On an untrusted network
  it needs a tunnel that `--tls-cert` would not have needed, and the honest
  alternative is to leave it off and use HTTPS.
- The internal endpoints nodes use to talk to each other check the caller's own
  credentials, not the fact that a node sent the request, so a coordinator can never
  grant more than the caller had. But nothing authenticates the *node*: anything that
  can reach the port and hold a valid credential can pose as a peer.

## Fixed

### 1.0.1 — an index named in a request body was not checked (affects 1.0.0)

Two issues, same root. `/{index}/_bulk` takes the index in its path as a
*default*: an action line may name its own, and that is where the write goes.
The authorization check only ever saw the path.

```
a key granted write on "posts" only:

POST /posts/_bulk
{"index":{"_index":"secrets","_id":"x"}}
{"id":"x", ...}

1.0.0 -> 201 created, and the document is in "secrets"
1.0.1 -> 403 security_exception, and it is not
```

The second is the same hole one layer earlier. Dynamic mapping runs over the
whole batch before any line is applied, to pay one index rebuild per batch
rather than one per document, and it resolved the same body-supplied index
names without checking them. So even once the write was refused, a caller
could still declare fields on — and thereby rebuild — an index they could not
write to, which is also a way to make that index do expensive work on demand.

**Who is affected.** Anyone running 1.0.0 with `--auth-file` and a role whose
write grant is narrower than every index. A deployment with no credentials
file is not *more* exposed by this, because everything was already open.
Read-only roles cannot reach either path.

**Fixed in 1.0.1.** Every index a request body names is now checked before it
is touched, by the write path and by the mapping pass. In a bulk the refusal
is that item's 403 rather than the request's, since earlier lines have already
been applied. `/_msearch` and `/_reindex`, both added in 1.0.1 and both naming
indices in their bodies, were built with the same check.

**If you cannot upgrade**, grant write only through `/{index}/_doc` and
`/v1/indices/{index}/_bulk` — the native bulk always uses the index in its
path — or give bulk-writing roles a grant that already covers every index they
could name, so that naming another is not an escalation.

Found while adding `/_msearch`, by the repository's own test that every route
must declare a required privilege.

## Reporting a vulnerability

Open a draft security advisory on the repository, or a regular issue if the problem is
already public. Please do not open a public issue describing an unpatched exploit.

Include what you did, what happened, and what you expected. A failing test or a `curl`
that reproduces it is the fastest route to a fix.

## Areas worth attacking

If you are looking for somewhere to start, these take untrusted input:

- The expression language parser (`wagon-expr`) — deeply nested or malformed source
  must return an error, never overflow the stack or panic.
- Regexp and wildcard patterns (`wagon-query`) — user patterns must not hang the server
  or escape into unintended regex semantics.
- The query DSL deserializer — malformed JSON and extreme values must be rejected
  cleanly.
- The write-ahead log reader (`wagon-ingest`) — a truncated or corrupted log must be
  detected, not silently applied.
- The socket frame decoder (`wagon-api/src/socket/wire.rs`) — it reads lengths an
  unauthenticated client chose, before any credential has been checked. A frame that
  lies about its own size must be refused without allocating what it claimed and
  without desynchronising the stream.

Resource exhaustion through expensive-but-valid queries is bounded rather than solved.
A request is checked before it runs against limits on result window, clause count,
query depth, term count, aggregation buckets, inner hits, pattern length and sort keys,
and refused with a 400 rather than attempted; `--rate-limit-rps` caps how often one
principal may ask. What none of that bounds is a query that is within every limit and
still expensive, so a caller who is permitted to search can still make a node work
hard. Finding one that is cheap to send and dear to answer is worth reporting.

Password verification is itself a target: argon2id is slow on purpose, which makes a
flood of distinct wrong passwords an efficient way to use up every core. Wagon caps how
many verify at once and answers 429 beyond that, and caches a verification for 60
seconds so a legitimate caller never reaches the cap. A way around either is worth
reporting.
