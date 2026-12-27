# The socket transport

A second way into the same server. One connection stays open and carries many
requests; each request is a length-prefixed binary frame instead of an HTTP
message.

It is **off unless `--socket-addr` names an address**. HTTP keeps its port and
its behaviour, it remains the default, and a deployment that does not set the
flag runs exactly what it ran before.

```bash
wagond --data-dir ./data --addr 0.0.0.0:8080 --socket-addr 0.0.0.0:8081
```

This page is the whole specification. Nothing below needs the Rust.

---

## Contents

- [When it is worth using](#when-it-is-worth-using)
- [The API is the HTTP API](#the-api-is-the-http-api)
- [Frames](#frames)
- [The request payload](#the-request-payload)
- [The response payload](#the-response-payload)
- [Pipelining](#pipelining)
- [Errors, and which ones close the connection](#errors-and-which-ones-close-the-connection)
- [Limits and backpressure](#limits-and-backpressure)
- [Shutdown](#shutdown)
- [Authentication](#authentication)
- [TLS](#tls)
- [Flags](#flags)
- [Writing a client](#writing-a-client)
- [Is it faster?](#is-it-faster)

---

## When it is worth using

For a client issuing a few hundred requests a second: not at all. HTTP is
fine, it is already there, and every tool you own speaks it.

For a client issuing thousands of small searches a second: HTTP/1.1's framing
and header parsing cost about ten microseconds a request, which is a fifth of
a search answered in fifty. This transport removes that, and lets one
connection carry many requests at once, which HTTP/1.1 cannot do. Note the
shape of it: a fixed cost removed, so the slower your searches the less it
buys you. Measure your own p50 before deciding -- see
[Is it faster?](#is-it-faster).

What it costs you: a second port to reach and to firewall, a client library
nobody else has written, no TLS of its own (see [TLS](#tls)), and no `curl`.

---

## The API is the HTTP API

Every request that arrives on the socket is turned into exactly the HTTP
request it describes and handed to the same router that serves port 8080 —
same routes, same handlers, same middleware. There is no second API surface
to learn and no second set of semantics to keep in step.

That is not an implementation detail; it is the guarantee:

- the **paths, methods, query strings and bodies** are the HTTP ones;
- **authentication and authorization** are the same check in the same place,
  so a socket request with no credentials gets the same 401, with the same
  `WWW-Authenticate` header and the same error body, as an HTTP one;
- **rate limiting** counts socket requests in the same buckets, keyed by the
  same identity (or by peer address when there is none);
- the **per-request cost limits** (`--max-search-size` and the rest) apply;
- the **error envelope** is the same `{"error": {"type": …, "message": …}}`;
- **metrics and tracing** record socket requests like any other.

---

## Frames

Everything in both directions is a frame:

```text
+--------------------+------------------------+
| u32 big-endian len | payload, `len` bytes   |
+--------------------+------------------------+
```

`len` counts the payload only, not the four bytes of the prefix itself. All
integers in this protocol are big-endian.

Length-prefixed rather than delimited: document bodies are arbitrary JSON, so
any delimiter would occur inside one and would have to be escaped on every
byte of every body.

A frame may not be longer than `--socket-max-frame-bytes` (default
67108864, 64 MiB). See [Errors](#errors-and-which-ones-close-the-connection)
for what happens when one is.

---

## The request payload

```text
u8        version          always 1
u8        kind             always 0 (request)
u64       id               yours to choose; echoed in the response
u16 + n   method           ASCII, e.g. "POST"
u16 + n   target           path and optional query, e.g.
                           "/v1/indices/posts/_search?refresh=true"
u16       header count
  u16 + n   header name
  u16 + n   header value
  ... repeated `header count` times
u32 + n   body
```

`u16 + n` means a two-byte big-endian length followed by that many bytes of
UTF-8.

Notes:

- **`target` must begin with `/`.** Absolute URLs and authority-form targets
  are refused: this is not a proxy.
- **Headers are whatever you would have sent over HTTP.** In practice that is
  `content-type: application/json` and, when the server has credentials
  configured, `authorization`. A name or value that is not a legal HTTP
  header is refused.
- **The body is the bytes you would have put in an HTTP body** — JSON for
  most routes, NDJSON for `_bulk`. It is not re-encoded. There is no
  MessagePack mode and no bincode mode: the handlers parse JSON, so any other
  encoding would have to be transcoded to JSON before it could be used, which
  costs more than the HTTP framing this transport exists to remove. It would
  also be a second representation of a document that could round-trip
  differently, and "the socket rounded my float differently" is not a bug
  anybody should have to find.
- **`id` need not be sequential and need not be unique**, but a client that
  reuses an id while the first is outstanding cannot tell the two answers
  apart. Use a counter.

---

## The response payload

```text
u8        version          always 1
u8        kind             1 = response, 2 = connection error
u64       id               the id of the request this answers;
                           0 for a connection error
u16       status           the HTTP status code, unchanged
u16       header count
  u16 + n   header name
  u16 + n   header value
u32 + n   body
```

The status and the body are byte for byte what the HTTP API would have
returned. The headers are the response's headers with the hop-by-hop ones
removed — `content-length`, `transfer-encoding`, `connection` and
`keep-alive` all describe an HTTP message and would be wrong here. Everything
else is carried, including `WWW-Authenticate` on a 401 and `Retry-After` on a
429.

---

## Pipelining

**A client may have many requests outstanding on one connection, and
responses may come back in any order.** Match them by `id`.

This is the transport's main design decision. Strict request/response
lockstep would be simpler to write a client for, but it caps a connection at
one request per round trip — which is what HTTP/1.1 keep-alive already gives
you, so the transport would buy almost nothing. It would also mean one slow
search blocks every cheap one queued behind it.

So a client should keep a map from id to whatever is waiting for the answer,
write requests as it has them, and dispatch each response to the entry its id
names. That is a dozen lines, paid once.

Responses are written by a single writer per connection, so frames never
interleave: you will always read a whole frame or nothing.

---

## Errors, and which ones close the connection

Three kinds, and the difference matters:

**1. An ordinary refusal.** The request was understood and the server said
no — 401, 403, 404, 429, 400 for a malformed body. This is a normal response
frame (`kind = 1`) carrying the status and the usual error envelope. The
connection is unaffected. Carry on.

**2. A bad request that is still a good frame.** The frame parsed, but the
method, the target or a header in it was not legal — `"GET /x"` as a method,
`"not-a-path"` as a target. This is also a normal response frame with status
400 under that request's id. The connection is unaffected, because the stream
itself is still trustworthy.

**3. A frame the server could not parse, or one that was too big.** Here the
server does not know where the next frame begins, so there is nothing to do
but stop. It sends one frame with `kind = 2` and `id = 0` — a *connection
error* — and then closes:

| Situation | Status | Meaning |
|---|---|---|
| The length prefix exceeds `--socket-max-frame-bytes` | 413 | The payload was never read, so the stream is lost. Send less, or raise the flag. |
| The payload is not a valid request (bad version, bad kind, truncated, trailing bytes) | 400 | Your encoder and this document disagree. |
| The connection cap is reached | 503 | Sent immediately on connect, before anything is read. |
| The server is shutting down | 503 | See [Shutdown](#shutdown). |

A connection error is always the last frame on that connection. Requests
already answered stay answered; anything still outstanding will not be.

---

## Limits and backpressure

- **`--socket-max-connections`** (default 1024) bounds how many connections
  the node holds. Over it, a connection is accepted only far enough to be
  sent the 503 above, which is kinder than a reset the client has to guess
  at.
- **256 requests may be outstanding per connection.** This is not
  configurable. When a connection reaches it the server stops reading from
  that socket, the kernel receive window closes, and the client's writes
  block — real backpressure rather than a queue that grows. A client does not
  need to track this; it will simply find its writes taking longer.
- **`--socket-max-frame-bytes`** (default 64 MiB) bounds what one client can
  make the server allocate before it has proved anything about itself.
- A client that sends requests and never reads the answers blocks its own
  requests, not the server's memory.

---

## Shutdown

When `wagond` is shutting down:

1. The listener stops accepting. New connections are refused by the kernel.
2. Requests already read are finished and their answers are written. A
   connection that is not done after 30 seconds, because its client does not
   read, is closed.
3. Every open connection gets a `kind = 2` frame with status 503 saying the
   node is going away, and is then closed.

A request that was only partly written when shutdown began is abandoned; the
503 is what tells you so, rather than a socket that just ends.

---

## Authentication

Exactly as over HTTP. Send the same `authorization` header you would send
there:

```text
Authorization: Basic base64(user:password)
Authorization: ApiKey base64(id:secret)
```

With no `--auth-file` the server authenticates nobody and permits everything
— on this port exactly as on the HTTP one. With one, every request needs
credentials some role permits, and a request without them gets 401 and a
`WWW-Authenticate` header. There is no per-connection login and no session:
each request carries its own credentials, like HTTP, because a transport
where authorization is established once and then assumed is a transport where
a long-lived connection outlives a revoked key.

---

## TLS

**There is none.** `--tls-cert` and `--tls-key` apply to the HTTP listener
only.

On an untrusted network, put the socket port behind something that does
encrypt — a service mesh, a WireGuard or SSH tunnel, or a private network you
actually trust. If you cannot, use the HTTPS port: a transport that saves
tens of microseconds is not worth sending credentials in the clear for.

---

## Flags

| Flag | Environment | Default | What it does |
|---|---|---|---|
| `--socket-addr` | `WAGON_SOCKET_ADDR` | unset | Address for the socket listener. Unset, there is no listener. |
| `--socket-max-connections` | `WAGON_SOCKET_MAX_CONNECTIONS` | 1024 | Connections held at once. |
| `--socket-max-frame-bytes` | `WAGON_SOCKET_MAX_FRAME_BYTES` | 67108864 | Largest frame read. |

---

## Writing a client

The whole of it, in pseudocode:

```text
connect(host, socket_port)
set TCP_NODELAY

send(id, method, target, headers, body):
    payload = u8(1) ++ u8(0) ++ u64(id)
            ++ u16len(method) ++ u16len(target)
            ++ u16(len(headers)) ++ for each: u16len(name) ++ u16len(value)
            ++ u32(len(body)) ++ body
    write(u32(len(payload)) ++ payload)

receive():
    len     = u32(read_exactly(4))
    payload = read_exactly(len)
    version = payload[0]          # must be 1
    kind    = payload[1]          # 1 = response, 2 = connection error, final
    id      = u64(payload[2..10])
    status  = u16(payload[10..12])
    ... headers, then u32-prefixed body
    if kind == 2: this connection is finished; read nothing more
    else: hand (status, headers, body) to whoever is waiting on `id`
```

Two things a first client usually gets wrong:

1. **Short reads.** `read` on a socket returns what has arrived, not what you
   asked for. Loop until you have all four prefix bytes, then loop until you
   have the whole payload.
2. **Assuming order.** The second response is not necessarily the answer to
   the second request. Use the id.

A worked implementation of both sides lives in
`crates/wagon-api/tests/socket.rs`; the encoder and decoder themselves are
`crates/wagon-api/src/socket/wire.rs`, which is small and readable and is the
definition if this page and it ever disagree.

---

## Is it faster?

Yes, by about a fifth, and that is the whole of it.

`cargo run --release --example socket-vs-http -p wagon-server` runs the
measurement: one process, one corpus, the same search both ways, both clients
keeping their connection open with `TCP_NODELAY` set. Run it on the machine
you care about. The numbers below are from one laptop, over 20,000 searches
against a 20,000-document corpus, and are not a promise.

```
sequential, one connection
           p50 us    p95 us   mean us     req/s
  http         52        64      52.7     18964
  socket       42        51      42.7     23422
  per request, the socket saves 10.0 us (19.0%)

32 in flight at once
  http       73509 req/s   (32 connections)
  socket     87687 req/s   (1 connection, 32 ids outstanding)
  socket is 1.19x http
```

What the measurement says:

- **The saving is a fixed cost per request, not a factor.** About ten
  microseconds of parsing and writing a request line, headers and a chunked
  body goes away. On a search answered in fifty microseconds that is a fifth.
  On a search answered in ten milliseconds it is a tenth of a percent. If
  your searches are slow, this transport cannot help you — the overhead it
  removes is not where your time is going. Measure your own p50 first: that
  single number decides whether any of this is worth it.
- **Pipelining does not widen the gap.** An earlier draft of this page
  predicted it would, on the reasoning that 32 outstanding requests over
  HTTP/1.1 costs 32 connections and 32 sockets to poll, against one
  connection here. The measurement disagrees: 1.19x concurrent against 1.19x
  sequential, the same ratio. Keeping 32 connections open is simply not
  expensive on a modern kernel, and both sides end up limited by the search
  itself rather than by the transport. Pipelining is still worth having — it
  is how you reach that throughput without managing a connection pool — but
  do not expect it to pay a second time.

So: one connection instead of a pool, and about 19% on small requests. If
your client is not issuing thousands of small requests a second, that will
not pay for a second protocol. Measure before adopting this.
