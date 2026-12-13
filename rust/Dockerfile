FROM rust:1-alpine AS builder
ARG TARGETARCH
RUN apk add --no-cache build-base
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,id=rbcs-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=rbcs-cargo-git-${TARGETARCH},target=/usr/local/cargo/git \
    --mount=type=cache,id=rbcs-target-${TARGETARCH},target=/build/target \
    cargo build --release --locked --workspace --bin rbcs \
    && cp /build/target/release/rbcs /usr/local/bin/rbcs

FROM alpine:3.21 AS release
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.authors="Walter Oggioni <walter.oggioni@agentmail.to>"
LABEL org.opencontainers.image.title=rbcs
LABEL org.opencontainers.image.description="Remote Build Cache Server"
LABEL org.opencontainers.image.version="${VERSION}"
LABEL org.opencontainers.image.revision="${REVISION}"
LABEL org.opencontainers.image.source=https://gitea.woggioni.net/woggioni/rbcs

RUN adduser -D -u 1000 rbcs \
    && mkdir -p /etc/rbcs /var/cache/rbcs /var/lib/rbcs \
    && chown rbcs:rbcs /var/cache/rbcs /var/lib/rbcs
COPY --from=builder /usr/local/bin/rbcs /usr/bin/rbcs
COPY conf/rbcs-server.toml /etc/rbcs/rbcs-server.toml

USER rbcs
WORKDIR /var/lib/rbcs
ENV RBCS_CONFIGURATION_DIR=/etc/rbcs
EXPOSE 8080
ENTRYPOINT ["/usr/bin/rbcs", "server"]
