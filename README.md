# Remote Build Cache Server

![License](https://img.shields.io/badge/license-MIT-green)

Speed up your builds by sharing and reusing unchanged build outputs across
your team.

Remote Build Cache Server (RBCS) is an HTTP remote build cache compatible
with the Gradle HTTP build cache and the Maven build cache extension. It
allows teams to share and reuse unchanged build and test outputs, cutting
build times for local and CI environments.

**Key features:**

- Works with the Gradle build cache, the Maven build cache extension and sccache
- Pluggable storage backends: in-memory, disk-backed, Redis, memcached and S3
- Flexible authentication: HTTP basic, TLS client certificates, or a client
  certificate subject DN forwarded by a reverse proxy
- Role-based access control and per-user/group/address quotas
- TLS, HAProxy proxy-protocol (v1/v2) and connection idle timeouts
- Optional OpenTelemetry span export

This repository contains the Rust implementation. The original Java/Kotlin
implementation was retired once parity was reached and remains available in
the git history.

## Building

Requires a recent Rust toolchain (edition 2024, Rust 1.85+), a C compiler and
the OpenSSL development headers, because the binary links against the
operating system's OpenSSL: `openssl` on Arch, `libssl-dev` on Debian and
Ubuntu, `openssl-dev` on Alpine. On Alpine, Rust links statically by default
and rejects the shared library, so build with
`RUSTFLAGS="-C target-feature=-crt-static"`.

```bash
cargo build --release
# binary: target/release/rbcs
```

All storage backends are compiled in by default. To build a smaller server
without Redis/memcache/OpenTelemetry:

```bash
cargo build --release --no-default-features --features redis,memcache
```

## Quickstart

```bash
# Start a server on 127.0.0.1:8080 with a filesystem cache.
# A default rbcs-server.toml is created on first run.
target/release/rbcs server

# Use a specific configuration file and exit after 30 seconds.
target/release/rbcs server -c /etc/rbcs/rbcs-server.toml -t 30s
```

Configuration files are looked up in `RBCS_CONFIGURATION_DIR` when set,
otherwise in the OS configuration directory (`~/.config/rbcs` on Linux).

### Gradle

```groovy
buildCache {
    remote(HttpBuildCache) {
        url = 'https://rbcs.example.com/'
        push = true
        credentials {
            username = 'build-cache-user'
            password = 'some-complicated-password'
        }
    }
}
```

### Maven

Configure the Maven build cache extension with the RBCS URL:

```xml
<remote enabled="true" id="rbcs">
    <url>https://rbcs.example.com/</url>
</remote>
```

### sccache

sccache can use RBCS as its WebDAV storage. `SCCACHE_WEBDAV_DISABLE_CREATE_DIR`
is required: without it, sccache sends a `PROPFIND` request before every write,
RBCS answers `405`, and sccache treats the cache as read-only, so nothing is
ever stored. The only symptom is `Cache write errors` in `sccache --show-stats`.

```bash
export SCCACHE_WEBDAV_ENDPOINT="https://rbcs.example.com/"
export SCCACHE_WEBDAV_DISABLE_CREATE_DIR=true
# Optional: HTTP basic authentication
export SCCACHE_WEBDAV_USERNAME="build-cache-user"
export SCCACHE_WEBDAV_PASSWORD="some-complicated-password"
```

When RBCS serves the cache under a `path` prefix, include it in the endpoint
URL (for example `https://rbcs.example.com/cache`). The user needs the `reader`
and `writer` roles. sccache verifies the server certificate against the
operating system trust store, so a private CA must be installed there.

sccache cannot present TLS client certificates, so `authentication.type` must
be `"none"` or `"basic"`; sccache's bearer token option is not accepted by RBCS.
Cache entries larger than `connection.max-request-size` (64 MiB by default)
are rejected with `413`.

Tested with sccache 0.19.0.

## Server configuration

The server reads a TOML file (`rbcs-server.toml` by default). String values
support `${env:NAME}` and `${env:NAME:-default}` interpolation, which is
applied to the raw file before parsing (comments are left untouched):

```toml
port = ${env:RBCS_PORT}
path = "${env:RBCS_CACHE_DIR}/rbcs"
```

A fully commented example is available in
[conf/rbcs-server.toml](conf/rbcs-server.toml), and the complete option
reference is in [doc/server_configuration.md](doc/server_configuration.md).

### Storage backends

| `type` | Description | Options |
|---|---|---|
| `in-memory` | Hash map with TTL and byte-size eviction | `max-age`, `max-size`, `digest`, `enable-compression`, `compression-level` |
| `filesystem` | Sharded files with atomic writes and background GC | `path`, `max-age`, `digest`, `enable-compression`, `compression-level` |
| `redis` | Redis `GET`/`SET ... EX` | `servers`, `max-age`, `key-prefix`, `digest`, `enable-compression`, `compression-level` |
| `memcache` | Memcached binary protocol | `servers`, `max-age`, `key-prefix`, `digest`, `enable-compression`, `compression-level` |
| `s3` | AWS S3 or compatible object store (Garage, MinIO) | `bucket`, `region`, `endpoint`, `access-key`, `secret-key`, `key-prefix`, `digest`, `max-age`, `enable-compression`, `compression-level`, `max-connections`, `connection-timeout` |

`digest` accepts `MD5`, `SHA-1`, `SHA-224`, `SHA-256`, `SHA-384`, `SHA-512`,
`SHA-512/224`, `SHA-512/256`, `SHA3-224`, `SHA3-256`, `SHA3-384` and
`SHA3-512` (case-insensitive). The filesystem backend defaults to
`SHA3-224`; other backends default to no hashing.

### Authentication

Authentication mechanisms are listed in order and tried in turn; multiple
entries may be combined:

```toml
[[authentication]]
type = "basic"   # one of "basic", "client-certificate", "forwarded-client-certificate"

[[users]]
name = "build-cache-user"
password = "$sha256$<base64-salt>$<base64-digest>"

[anonymous]

[[groups]]
name = "readers"
roles = ["reader"]
users = ["anonymous"]

[[groups]]
name = "writers"
roles = ["reader", "writer", "healthcheck"]
users = ["build-cache-user"]
```

Generate a password hash with `rbcs password`. The first mechanism whose
credentials are present assigns the user; when none has credentials the request
continues as `anonymous`. Invalid credentials are rejected with `401` without
trying later mechanisms. Roles map to HTTP requests:
`reader` grants `GET` and `HEAD` on cache keys, `writer` grants `PUT`, and
`healthcheck` grants the health check, a `GET` or `HEAD` without a key.
The `[anonymous]` section enables unauthenticated access; anonymous clients
can be added to groups like any other user. Omitting `authentication` or
setting it to an empty list disables authentication and role checks.

Groups can also limit their members to cache keys under specific path
prefixes with `paths`; every entry must end with `/`:

```toml
[[groups]]
name = "team-a"
roles = ["reader", "writer"]
users = ["team-a-user"]
paths = ["/team-a/"]
```

A user may only access keys starting with one of the paths of their groups
and receives `403` otherwise. A user with no paths, or with the path `/`,
may access any key. A `GET /` (or `HEAD /`) with no key is always the health
check and is exempt from path restrictions; `POST /` is always `405`.

TLS client certificates are authenticated by extracting attributes from the
subject's X.500 name. Chains are verified by OpenSSL, which accepts any key
type, curve and signature algorithm its default security level allows: for
example ECDSA on P-256, P-384 or P-521, Ed25519 and RSA of at least 2048
bits, signed with SHA-2 or SHA-3. SHA-1 and SHA-224 signatures are refused:

```toml
[tls]
cert-file = "/etc/rbcs/server.pem"
key-file = "/etc/rbcs/server.key"
client-ca-file = "/etc/rbcs/ca.pem"
require-client-certificate = false

[[authentication]]
type = "client-certificate"

[authentication.user-extractor]
attribute-name = "CN"
pattern = "(.*)"

[authentication.group-extractor]
attribute-name = "O"
pattern = "(.*)"
```

When TLS is terminated by a reverse proxy, the subject DN can be forwarded in
a header. The proxy must be listed in `bind.trusted-proxies`:

```toml
[bind]
host = "0.0.0.0"
port = 8080
trusted-proxies = ["10.0.0.0/8"]

[[authentication]]
type = "forwarded-client-certificate"
header-name = "X-Client-Cert-Subject-DN"
```

### Quotas

Quotas are token buckets defined per user, per group or for anonymous
clients (per client address):

```toml
[anonymous]
quota = { calls = 10, period = "60s", max-available-calls = 10, initial-available-calls = 10 }

[[groups]]
name = "writers"
roles = ["writer"]
users = ["build-cache-user"]
user-quota = { calls = 50, period = "1s" }
group-quota = { calls = 1000, period = "1m" }
```

By default requests over quota receive `429 Too Many Requests` with a
`Retry-After` header. With `[rate-limiter] delay-response = true` the server
waits instead, as long as the wait is shorter than half of the smallest
connection timeout.

### Proxy protocol

```toml
[bind]
host = "0.0.0.0"
port = 8080
proxy-protocol = true
trusted-proxies = ["192.168.0.0/24"]
```

Both version 1 and version 2 of the HAProxy proxy protocol are supported. An
empty `trusted-proxies` list trusts every proxy.

## Client

The client is configured with `rbcs-client.toml` (see
[conf/rbcs-client.toml](conf/rbcs-client.toml) and
[doc/client_configuration.md](doc/client_configuration.md)):

```bash
# List profiles
rbcs client

# Store a file under an explicit key
rbcs client -p local put -k my/key -v artifact.tar.gz

# Store a file under a content-derived key, served inline in browsers
rbcs client -p local put -i -v report.html

# Retrieve a value
rbcs client -p local get -k my/key -v artifact.tar.gz

# Health check
rbcs client -p local health

# Load test: 10000 entries of 4 KiB
rbcs client -p local benchmark -e 10000 -s 4096
```

When no key is given, the client derives a stable UUID-shaped key from the
file content (or generates a random one when reading from stdin).

## Docker

```bash
docker build -t rbcs .
docker run -p 8080:8080 -v $PWD/rbcs-server.toml:/etc/rbcs/rbcs-server.toml rbcs
```

The image contains all storage backends (Redis, memcached and S3) and
OpenTelemetry support. CI publishes it as `gitea.woggioni.net/woggioni/rbcs`
with the `latest` and `<version>` tags on releases, and `dev` on the `dev`
branch. The image is built for `linux/amd64` only for now; the `linux/arm64`
build is disabled until it has been verified on that platform.

## Development

```bash
cargo test --workspace --all-features   # unit + integration tests
cargo fmt --all                         # formatting
cargo clippy --workspace --all-features # lints
```

The workspace is organized as:

| Crate | Contents |
|---|---|
| `rbcs-api` | backend trait, message types, value envelope |
| `rbcs-common` | TOML configuration, CIDR/digest/password helpers, logging, remote-backend plumbing (connection pool, value spooling, streamed reads) |
| `rbcs-server` | HTTP server, authentication, throttling, in-memory and filesystem caches |
| `rbcs-server-redis` | Redis backend (feature `redis`) |
| `rbcs-server-memcache` | Memcached binary protocol backend (feature `memcache`) |
| `rbcs-server-s3` | S3 backend (feature `s3`) |
| `rbcs-server-otel` | OTLP export of `tracing` spans (feature `otel`) |
| `rbcs-client` | asynchronous client library |
| `rbcs-cli` | the `rbcs` binary |

Deployment examples are available in [benchmark/](benchmark/).

## Differences from the Java implementation

The HTTP protocol is unchanged, so existing Gradle and Maven setups keep
working. Everything else is new:

* **Configuration** is TOML instead of XML; the XML schema and XSD validation
  are replaced by strict deserialization plus explicit validation.
* **Password hashes** use salted SHA-256 strings
  (`$sha256$<base64-salt>$<base64-digest>`). Hashes from the Java version are
  not accepted; regenerate them with `rbcs password`.
* **TLS** uses PEM certificate/key files (OpenSSL). JKS and PKCS#12 keystores
  are not supported; convert them to PEM, e.g. with
  `openssl pkcs12 -in keystore.p12 -out server.pem -nodes`.
* **Cached values** use a versioned native envelope instead of Java
  serialization, so caches from the Java server (and mixed Java/Rust
  deployments sharing Redis or memcached) are not compatible.
* **Plugins** are Cargo features compiled into the binary instead of
  `plugins/` directories loaded through `ServiceLoader`.
* **Logging** uses `tracing`; verbosity is controlled with `RUST_LOG`.
* The `rbcs-servlet` Jakarta module and the published Java API have no Rust
  equivalent.
