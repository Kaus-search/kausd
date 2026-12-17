# syntax=docker/dockerfile:1
#
# Kaus — production image for `kausd` (the server) and `kausctl` (the CLI).
#
#   docker build -t kaus:dev .
#   docker run --rm -p 8080:8080 -v kaus-data:/var/lib/kaus kaus:dev
#
# Two stages: a full Rust toolchain to build, a minimal Debian to run. The
# runtime stage carries no compiler, no cargo registry and no source.

# ---------------------------------------------------------------------------
# Builder
# ---------------------------------------------------------------------------
# Pinned on purpose. Floating on `rust:latest` means a toolchain bump can break
# a release build with no change on our side. Bump this deliberately.
FROM rust:1.100-bookworm AS builder

WORKDIR /src

ENV CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0 \
    CARGO_NET_RETRY=5

# Dependency caching, step 1: manifests only.
#
# The whole point is that this layer changes only when a Cargo.toml or the
# lockfile changes, so the (long) dependency compile below is reused across
# ordinary source edits. Listing every crate explicitly is deliberate: a glob
# cannot preserve the directory structure, and a new crate that nobody adds
# here should fail the build loudly rather than be silently left out.
#
# Note: `rust-toolchain.toml` is NOT copied. It pins `channel = "stable"`,
# which would make rustup download whatever stable is on the day of the build
# and quietly defeat the pinned base image above.
# One line per crate, and it has to be one line per crate: a single
# `COPY crates crates` here would pull in the sources too and defeat the
# whole point of this stage, which is to let the third-party dependency
# graph cache independently of our own code.
#
# The cost is that the list rots. It did: `kaus-auth` was added and this was
# not, so every image build failed on a workspace member whose manifest was
# missing. CI's "the Dockerfile lists every crate" step catches exactly this
# and did catch it -- the failure was sitting in a red build nobody had
# opened. Adding a crate means adding a line here.
COPY Cargo.toml Cargo.lock ./
COPY crates/kaus-analysis/Cargo.toml  crates/kaus-analysis/Cargo.toml
COPY crates/kaus-api/Cargo.toml       crates/kaus-api/Cargo.toml
COPY crates/kaus-auth/Cargo.toml      crates/kaus-auth/Cargo.toml
COPY crates/kaus-cli/Cargo.toml       crates/kaus-cli/Cargo.toml
COPY crates/kaus-collect/Cargo.toml   crates/kaus-collect/Cargo.toml
COPY crates/kaus-core/Cargo.toml      crates/kaus-core/Cargo.toml
COPY crates/kaus-counters/Cargo.toml  crates/kaus-counters/Cargo.toml
COPY crates/kaus-docstore/Cargo.toml  crates/kaus-docstore/Cargo.toml
COPY crates/kaus-es/Cargo.toml        crates/kaus-es/Cargo.toml
COPY crates/kaus-expr/Cargo.toml      crates/kaus-expr/Cargo.toml
COPY crates/kaus-index/Cargo.toml     crates/kaus-index/Cargo.toml
COPY crates/kaus-ingest/Cargo.toml    crates/kaus-ingest/Cargo.toml
COPY crates/kaus-painless/Cargo.toml  crates/kaus-painless/Cargo.toml
COPY crates/kaus-parity/Cargo.toml    crates/kaus-parity/Cargo.toml
COPY crates/kaus-query/Cargo.toml     crates/kaus-query/Cargo.toml
COPY crates/kaus-schema/Cargo.toml    crates/kaus-schema/Cargo.toml
COPY crates/kaus-server/Cargo.toml    crates/kaus-server/Cargo.toml
COPY crates/kaus-snapshot/Cargo.toml  crates/kaus-snapshot/Cargo.toml

# Dependency caching, step 2: stub out every crate so cargo can resolve the
# workspace and compile the third-party dependency graph without any of our
# own code existing yet.
RUN set -eux; \
    for dir in crates/*/; do \
        mkdir -p "${dir}src"; \
        : > "${dir}src/lib.rs"; \
        echo 'fn main() {}' > "${dir}src/main.rs"; \
    done

# Dependency caching, step 3: build the dependency graph.
#
# `--locked` by default, so a release image is built from exactly the versions
# resolved in Cargo.lock and never silently picks up a newer patch release. It
# also fails loudly when Cargo.lock is out of date with respect to the crate
# manifests, which is a real defect in a repository, not an inconvenience.
#
# If you are mid-refactor and the lockfile has not caught up yet, build with
# `--build-arg CARGO_LOCKED=` to let cargo re-resolve. Do not do that for a
# release.
ARG CARGO_LOCKED=--locked
RUN cargo fetch ${CARGO_LOCKED}
RUN cargo build --release ${CARGO_LOCKED} --bin kausd --bin kausctl

# Now the real sources. The `rm -rf` matters: COPY merges rather than replaces,
# so without it the stub `src/main.rs` files would linger in library-only
# crates and cargo would keep building phantom binaries from them.
RUN rm -rf crates
COPY crates crates

# Touch so cargo cannot mistake a context timestamp for an unchanged file.
RUN find crates -name '*.rs' -exec touch {} + \
 && cargo build --release ${CARGO_LOCKED} --bin kausd --bin kausctl \
 && strip target/release/kausd target/release/kausctl \
 && mkdir -p /out \
 && cp target/release/kausd target/release/kausctl /out/

# ---------------------------------------------------------------------------
# Runtime
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

ARG VERSION=1.0.0
LABEL org.opencontainers.image.title="kausd" \
      org.opencontainers.image.description="Kaus search engine server" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/Kaus-search/kausd"

# ca-certificates: kausctl talks HTTPS. curl: the HEALTHCHECK below needs
# *something* that speaks HTTP, and bookworm-slim ships neither curl nor wget.
# This is the one reason this image is not distroless.
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl; \
    rm -rf /var/lib/apt/lists/*

# Fixed uid/gid 65532 ("nonroot", the distroless convention) so that a
# PersistentVolume's ownership survives an image change.
RUN set -eux; \
    groupadd --system --gid 65532 nonroot; \
    useradd --system --uid 65532 --gid 65532 --no-create-home \
            --home-dir /var/lib/kaus --shell /usr/sbin/nologin nonroot; \
    mkdir -p /var/lib/kaus; \
    chown 65532:65532 /var/lib/kaus

COPY --from=builder /out/kausd   /usr/local/bin/kausd
COPY --from=builder /out/kausctl /usr/local/bin/kausctl

# The dashboard's assets. They are read from disk per request, so they live
# outside the data directory: WORKDIR is /var/lib/kaus, which is a volume, and
# the default --dashboard-dir of ./dashboard would resolve into it and vanish
# the moment one is mounted.
COPY dashboard /usr/share/kaus/dashboard

# Defaults. Every one of these has a matching `--flag`; the flag wins.
ENV KAUS_DASHBOARD_DIR=/usr/share/kaus/dashboard \
    KAUS_DATA_DIR=/var/lib/kaus \
    KAUS_ADDR=0.0.0.0:8080 \
    KAUS_COMMIT_INTERVAL_MS=1000 \
    KAUS_SNAPSHOT_INTERVAL_S=900 \
    KAUS_WAL_SYNC=interval \
    KAUS_LOG_FORMAT=json \
    KAUS_LOG_LEVEL=info \
    RUST_BACKTRACE=1

# The healthcheck, as a script: it has to read /proc/1/cmdline, which does not
# fit in a Dockerfile string.
COPY docker/healthcheck.sh /usr/local/bin/kaus-healthcheck
RUN chmod 0755 /usr/local/bin/kaus-healthcheck

# Index segments, the write-ahead log and snapshot staging all live here. A
# replica that loses this directory is not broken — it restores a snapshot and
# replays — but it is slow to come back, so give it a real volume.
VOLUME ["/var/lib/kaus"]

EXPOSE 8080

# Liveness only. `/healthz` answers as soon as the process is up; `/readyz`
# stays false while a snapshot is being restored and the log replayed, which is
# exactly what you do NOT want a container healthcheck to wait on — Docker
# would mark a perfectly healthy, still-replaying container unhealthy.
#
# `start-period` still gives a slow start some grace before failures count.
#
# The port is resolved by docker/healthcheck.sh rather than inline, because
# inline it was wrong: `--addr` wins over `KAUS_ADDR`, so expanding the env
# var probed 8080 on any container started with `--addr`, forever, while the
# server answered perfectly on the port it was actually given.
HEALTHCHECK --interval=15s --timeout=3s --start-period=60s --retries=3 \
    CMD ["/usr/local/bin/kaus-healthcheck"]

USER 65532:65532
WORKDIR /var/lib/kaus

ENTRYPOINT ["/usr/local/bin/kausd"]
