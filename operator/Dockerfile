# syntax=docker/dockerfile:1
#
# The Wagon operator. Built from the `operator/` directory as its own context,
# because it is a standalone cargo project and not a member of the engine
# workspace:
#
#     docker build -t ghcr.io/wagondb/wagon-operator:0.1.0 operator/
#
# Distroless here, unlike the wagond image. The operator does serve HTTP now
# (/healthz, /readyz and /metrics on :9090), but a distroless image has no
# curl or wget to write a HEALTHCHECK with, and the probes that matter are
# Kubernetes' own in deploy/deployment.yaml. Nothing here needs a shell.

FROM rust:1.100-bookworm AS builder

WORKDIR /src
ENV CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0 \
    CARGO_NET_RETRY=5

# Manifests first, so the dependency compile is cached across source edits.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs
ARG CARGO_LOCKED=--locked
RUN cargo build --release ${CARGO_LOCKED}

COPY src src
COPY examples examples
RUN find src -name '*.rs' -exec touch {} + \
 && cargo build --release ${CARGO_LOCKED} \
 && strip target/release/wagon-operator

# Emit the CRD from the binary we just built, so the YAML in the image can
# never drift from the Rust types that produced it.
RUN ./target/release/wagon-operator --emit-crd > /wagonclusters.wagon.sh.yaml

FROM gcr.io/distroless/cc-debian12:nonroot AS runtime

ARG VERSION=0.1.0
LABEL org.opencontainers.image.title="wagon-operator" \
      org.opencontainers.image.description="Kubernetes operator for Wagon" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/wagondb/wagondb"

COPY --from=builder /src/target/release/wagon-operator /usr/local/bin/wagon-operator
# `kubectl apply -f <(docker run --rm IMAGE --emit-crd)` works, but having the
# file in the image means you can also just copy it out.
COPY --from=builder /wagonclusters.wagon.sh.yaml /crds/wagonclusters.wagon.sh.yaml

ENV WAGON_OPERATOR_LOG_FORMAT=json \
    WAGON_OPERATOR_LOG_LEVEL=info \
    WAGON_OPERATOR_PROBE_ADDR=0.0.0.0:9090 \
    RUST_BACKTRACE=1

# /healthz, /readyz and /metrics. Documentation only; nothing reads EXPOSE.
EXPOSE 9090

# 65532:65532 — the `nonroot` user baked into the distroless tag.
USER 65532:65532

ENTRYPOINT ["/usr/local/bin/wagon-operator"]
