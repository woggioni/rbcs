# Builder and release image share the Alpine version, so the binary runs
# against the same system OpenSSL it was linked with.
ARG ALPINE_VERSION=3.25
FROM rust:1-alpine${ALPINE_VERSION} AS builder
ARG TARGETARCH
ARG VERSION=dev
# openssl-dev provides the headers for linking against the system OpenSSL.
RUN apk add --no-cache build-base openssl-dev
# Alpine's Rust targets link statically by default, which rejects the shared
# OpenSSL library; this produces an ordinary dynamically linked binary.
ENV RUSTFLAGS="-C target-feature=-crt-static"
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,id=rbcs-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=rbcs-cargo-git-${TARGETARCH},target=/usr/local/cargo/git \
    --mount=type=cache,id=rbcs-target-${TARGETARCH},target=/build/target \
    RBCS_VERSION="${VERSION}" cargo build --release --locked --workspace --bin rbcs \
    && cp /build/target/release/rbcs /usr/local/bin/rbcs

FROM alpine:${ALPINE_VERSION} AS release
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.authors="Walter Oggioni <walter.oggioni@agentmail.to>"
LABEL org.opencontainers.image.title=rbcs
LABEL org.opencontainers.image.description="Remote Build Cache Server"
LABEL org.opencontainers.image.version="${VERSION}"
LABEL org.opencontainers.image.revision="${REVISION}"
LABEL org.opencontainers.image.source=https://gitea.woggioni.net/woggioni/rbcs

# Runtime dependencies of the binary: libssl3 is the TLS library it is
# linked against and libgcc the unwinder; ca-certificates is the system
# trust store for outgoing HTTPS connections.
RUN apk add --no-cache ca-certificates libssl3 libgcc \
    && adduser -D -u 1000 rbcs \
    && mkdir -p /etc/rbcs /var/cache/rbcs /var/lib/rbcs \
    && chown rbcs:rbcs /var/cache/rbcs /var/lib/rbcs
COPY --from=builder /usr/local/bin/rbcs /usr/bin/rbcs
COPY conf/rbcs-server.toml /etc/rbcs/rbcs-server.toml

USER rbcs
WORKDIR /var/lib/rbcs
ENV RBCS_CONFIGURATION_DIR=/etc/rbcs
EXPOSE 8080
ENTRYPOINT ["/usr/bin/rbcs", "server"]
