# AGENTS.md — Coding Agent Guide for RBCS

## Project Overview

RBCS (Remote Build Cache Server) is a remote build cache for Gradle and Maven,
implemented as a Rust workspace at the repository root. It speaks the same HTTP
protocol as the original Java implementation, which was retired and is
available in the git history.

The workspace produces a single binary, `rbcs`, with three subcommands:
`server` (the cache server), `password` (salted SHA-256 hash generation) and
`client` (`get`, `put`, `health`, `benchmark`). The stack is tokio + hyper 1.x
for HTTP, OpenSSL for TLS, clap for the CLI and tracing for logging.

**Crates** (all under `crates/`):

| Crate | Contents |
|---|---|
| `rbcs-api` | `CacheBackend` trait, streaming byte types, versioned value envelope, roles |
| `rbcs-common` | TOML configuration + validation, CIDR/digest/password/key-mapping helpers, logging; the remote backends' connection pool, value spool and streamed reads (uses tokio) |
| `rbcs-server` | HTTP server, authentication/RBAC, throttling, in-memory and filesystem caches |
| `rbcs-server-redis` | Redis backend, optional (feature `redis`) |
| `rbcs-server-memcache` | Memcached binary protocol backend, optional (feature `memcache`) |
| `rbcs-server-s3` | S3 backend, optional (feature `s3`) |
| `rbcs-server-otel` | OTLP span export via `tracing-opentelemetry`, optional (feature `otel`) |
| `rbcs-client` | asynchronous client library with retry/backoff |
| `rbcs-cli` | the `rbcs` binary |

## Build Commands

```bash
cargo build                                    # debug build
cargo build --release                          # release binary at target/release/rbcs
cargo check --workspace --all-features         # type check everything
cargo build --no-default-features --features redis,memcache   # trimmed build
```

The binary links against the operating system's OpenSSL, so the build needs
its development headers (`libssl-dev` on Debian and Ubuntu, `openssl` on
Arch, `openssl-dev` on Alpine). The Dockerfile pins builder and release
images to the same Alpine version so that the binary runs with the library it
was linked against. On Alpine, Rust links statically by default and rejects
the shared library, so the build runs with
`RUSTFLAGS="-C target-feature=-crt-static"`.

## Test Commands

```bash
cargo test --workspace --all-features          # all tests, all features
cargo test -p rbcs-server                      # one crate
cargo test -p rbcs-server --test security      # one integration test binary
cargo test -p rbcs-server --test security tls_client_certificate_authentication
cargo test -p rbcs-common shipped_examples     # example configs stay valid
```

Tests are integration-style: they start real servers on ephemeral ports and
drive them with hyper/reqwest clients. TLS tests generate certificates with
`rcgen`; the memcache and Redis backends are tested against in-process mock
servers.

## Lint / Format

```bash
cargo fmt --all
cargo clippy --workspace --all-features --all-targets
```

CI enforces formatting and runs the full test suite; keep clippy warning-free.

## Code Style Guidelines

- **Edition 2024**, standard `rustfmt` formatting, no `unsafe` outside of
  test environment manipulation.
- **Error handling**: `thiserror` for library errors (`CacheError` in
  `rbcs-api`, `ConfigError` in `rbcs-common`, `ServerError`/`HttpError` in
  `rbcs-server`), `anyhow` only at the CLI boundary. No `unwrap()` in
  non-test code unless the invariant is proven by validation (document it).
- **Async**: tokio; `async_trait` for the `CacheBackend` trait; never block
  inside async functions. Streaming is expressed with
  `rbcs_api::ByteStream` (`Stream<Item = io::Result<Bytes>>`); avoid buffering
  whole request bodies in memory in server code.
- **Logging**: `tracing` macros with structured fields, for example
  `debug!(key = %key, "cache hit")`. `println!` is only for user-facing CLI
  output.
- **Configuration**: the TOML schema lives in
  `rbcs-common/src/config.rs`. Structs use
  `#[serde(deny_unknown_fields, rename_all = "kebab-case")]`, defaults live in
  `mod defaults`, and every rule that serde cannot express goes into
  `validate()`. Add tests for new fields, including invalid values.
- **Features**: Redis/memcache/S3/OTel must remain optional. When adding a
  backend, implement `CacheBackend` in its own crate and extend the
  `#[cfg(feature = ...)]` arms of `cache::create_backend`.
- **Storage format**: all backends store values through
  `rbcs_api::envelope` (magic/version/flags/metadata/payload). Do not invent
  per-backend formats.
- **Tests**: unit tests in `#[cfg(test)] mod tests` next to the code;
  integration tests in `crates/<crate>/tests/`. Prefer real sockets and
  temporary directories over mocks.
- **Comments/docs**: doc comments on public items; inline comments only where
  the logic is non-obvious.

## HTTP Protocol

- `GET /<key>` → `200` with the stored body (optionally compressed) and an
  `ETag` (weak when a transfer encoding is negotiated), `304` when
  `If-None-Match` matches it, or `404`
- `HEAD /<key>` → the `GET` status and headers without a body
- `PUT /<key>` → `201` with the key as body; `Content-Type` and
  `Content-Disposition` are stored as metadata; `413` when the body exceeds
  `connection.max-request-size`
- `GET /` (or `HEAD /`), with no key, → `200` with an empty body (health
  check); under a configured `path` prefix the base path is the health
  check. It needs the `healthcheck` role when authentication is enabled.
- Requests outside the configured `path` prefix → `400`; unsupported methods
  (anything but `GET`, `HEAD`, `PUT`) → `405` with `Allow: GET, HEAD, PUT`,
  without checking authentication; failed authentication → `401`; missing
  role or key outside the user's group `paths` → `403` (quota is checked
  first, so forbidden requests still consume it); over quota → `429` with
  `Retry-After`

## Configuration

TOML files (`rbcs-server.toml`, `rbcs-client.toml`), discovered through
`RBCS_CONFIGURATION_DIR` or the OS config directory. `${env:NAME}` /
`${env:NAME:-default}` interpolation is applied to code lines only (comments
are left untouched). Examples live in `conf/` and are validated by a
test in `rbcs-common`.

## Module Dependency Graph

```
rbcs-api                       → (standalone)
rbcs-common                    → rbcs-api
rbcs-server                    → rbcs-api, rbcs-common, [rbcs-server-redis], [rbcs-server-memcache], [rbcs-server-s3]
rbcs-server-redis              → rbcs-api, rbcs-common
rbcs-server-memcache           → rbcs-api, rbcs-common
rbcs-server-s3                 → rbcs-api, rbcs-common
rbcs-server-otel               → (standalone, tracing/OTel only)
rbcs-client                    → rbcs-api, rbcs-common
rbcs-cli                       → all of the above
```
