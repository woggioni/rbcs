# Server Configuration

The RBCS server is configured with a TOML file (`rbcs-server.toml` by default).
The schema is strict: unknown fields, invalid values and references to undefined
users fail startup.

See [conf/rbcs-server.toml](../conf/rbcs-server.toml) for a complete commented
example.

## File discovery

The server resolves the configuration file in this order:

1. The path passed to `rbcs server -c <path>` / `--config-file <path>`.
2. `$RBCS_CONFIGURATION_DIR/rbcs-server.toml` when `RBCS_CONFIGURATION_DIR` is
   set and non-empty.
3. `<os-config-dir>/rbcs-server.toml` (`~/.config/rbcs/rbcs-server.toml` on
   Linux).

If the resolved file does not exist, `rbcs server` creates it with a default
filesystem-backed configuration (`127.0.0.1:8080`, `max-age = "7d"`,
`digest = "SHA3-224"`, OS cache directory, no authentication).

## Value syntax and interpolation

- **Durations** use `humantime` syntax, such as `"100ms"`, `"30s"`, `"5m"`,
  `"12h"`, `"7d"` (or combined forms like `"1h 30m"`).
- **Byte sizes** accept a plain integer (`67108864`), a hexadecimal string
  (`"0x4000000"`), or a number with a decimal (`B`, `k`/`kB`, `M`/`MB`,
  `G`/`GB`, `T`/`TB`) or binary (`Ki`/`KiB`, `Mi`/`MiB`, `Gi`/`GiB`, `Ti`/`TiB`)
  unit, case-insensitive (for example `"64MiB"` or `"1.5GiB"`).
- **Environment interpolation** is applied to the raw file before TOML parsing,
  so it works for any value type (numbers, booleans, strings):
  - `${env:NAME}` — replaced with the value of `NAME`; startup fails if `NAME`
    is unset.
  - `${env:NAME:-default}` — falls back to `default` when `NAME` is unset.
  - `$$` — literal `$` (a lone `$` not followed by `$` or `{`, such as in
    password hashes, is left untouched).
  - Comments (`# ...`) are not interpolated.

```toml
[bind]
port = ${env:RBCS_PORT:-8080}

[cache]
type = "filesystem"
path = "${env:RBCS_CACHE_DIR:-/var/cache/rbcs}"
```

## Top-level options

| Field | Type | Default | Description |
|---|---|---|---|
| `path` | string | none | Optional URI path prefix under which the cache is served (e.g. `"/cache"` serves keys at `http://host/cache/<key>`). Non-empty values must start with `/`; empty string or `"/"` means no prefix. Requests outside the prefix receive `400`. |

## `[bind]`

Server socket settings.

| Field | Type | Default | Description |
|---|---|---|---|
| `host` | string | `"127.0.0.1"` | Bind address. |
| `port` | integer | `8080` | TCP port. |
| `backlog` | integer | `1024` | Listen queue length for incoming connections. |
| `proxy-protocol` | boolean | `false` | Expect a HAProxy proxy-protocol (v1 or v2) header on every connection to recover the real client IP. Connections without a valid header are closed. |
| `trusted-proxies` | list of CIDR | `[]` | IPv4/IPv6 CIDR ranges (e.g. `["192.168.0.0/24", "::1/128"]`) identifying trusted proxies. For `proxy-protocol`, an empty list trusts every proxy; for `forwarded-client-certificate` authentication, a non-empty list is required and untrusted peers presenting a forwarded certificate are rejected with `401`. |

## `[connection]`

Connection timeouts and request limits. Setting a timeout to `"0s"` disables it;
setting `max-request-size` to `0` disables the body size limit.

| Field | Type | Default | Description |
|---|---|---|---|
| `idle-timeout` | duration | `"30s"` | Close connections after this period without reads or writes. |
| `read-idle-timeout` | duration | `"60s"` | Close connections after this period without reads. |
| `write-idle-timeout` | duration | `"60s"` | Close connections after this period without writes. |
| `max-request-size` | byte size | `"64MiB"` | Maximum accepted `PUT` body size; larger requests receive `413`. |
| `chunk-size` | byte size | `"64KiB"` | Accepted by the schema, currently not applied (the server streams in fixed 64 KiB chunks). |

## `[rate-limiter]`

Controls how the server responds when a [quota](#quotas) is exceeded.

| Field | Type | Default | Description |
|---|---|---|---|
| `delay-response` | boolean | `false` | When `false`, requests over quota receive `429 Too Many Requests` with a `Retry-After` header. When `true`, the server waits for a token instead, as long as the wait is shorter than half of the smallest non-zero connection timeout; longer waits still return `429`. |
| `max-queued-messages` | integer | `100` | Accepted by the schema, currently not applied. |
| `message-buffer-size` | byte size | `"1MiB"` | Accepted by the schema, currently not applied. |

## `[cache]`

Required. Selects and configures the storage backend via `type`.

### Common options

All five backends accept these fields:

| Field | Type | Default | Description |
|---|---|---|---|
| `type` | string | *(required)* | One of `"in-memory"`, `"filesystem"`, `"redis"`, `"memcache"`, `"s3"`. |
| `max-age` | duration | `"1d"` | Entry lifetime. (The auto-generated default server config sets `"7d"`.) |
| `digest` | string | none (`"SHA3-224"` for `filesystem`) | Optional key hashing algorithm. Accepted values (case-insensitive, `-`/`_` ignored): `MD5`, `SHA-1`, `SHA-224`, `SHA-256`, `SHA-384`, `SHA-512`, `SHA-512/224`, `SHA-512/256`, `SHA3-224`, `SHA3-256`, `SHA3-384`, `SHA3-512`. |
| `enable-compression` | boolean | `true` | Compress stored payloads with zlib. |
| `compression-level` | integer | `-1` | Zlib compression level from `-1` (library default) to `9` (`0` disables compression). |

### `in-memory`

Stores entries in a hash map. Expired entries are pruned in the background and
on read; when the stored payload size exceeds `max-size`, entries with the
earliest expiry are evicted first.

| Field | Type | Default | Description |
|---|---|---|---|
| `max-size` | byte size | `"16MiB"` | Maximum total stored payload size (must be greater than `0`). |

```toml
[cache]
type = "in-memory"
max-age = "1d"
max-size = "256MiB"
```

### `filesystem`

Stores entries as files sharded into 2-character subdirectories with atomic
writes (`rename`). A background task removes files older than `max-age`. When
`digest` is omitted, keys are hashed with `SHA3-224`.

| Field | Type | Default | Description |
|---|---|---|---|
| `path` | path | OS cache directory (`~/.cache/rbcs` on Linux) | Root directory for cached files. Created automatically if missing. |

```toml
[cache]
type = "filesystem"
path = "/var/cache/rbcs"
max-age = "7d"
digest = "SHA3-224"
```

### `redis`

Requires the `redis` Cargo feature (enabled by default). Stores values via
`SET ... EX` (or `SET` without expiry when `max-age = "0s"`). When multiple
servers are listed, keys are distributed across them using a deterministic XOR
checksum.

| Field | Type | Default | Description |
|---|---|---|---|
| `servers` | list of tables | *(required, non-empty)* | Redis endpoints. |
| `key-prefix` | string | none | Suffix appended to keys (`<key><key-prefix>`) before optional `digest` hashing. |

Each entry in `servers`:

| Field | Type | Default | Description |
|---|---|---|---|
| `host` | string | *(required)* | Redis hostname or IP. |
| `port` | integer | *(required)* | Redis TCP port. |
| `password` | string | none | Password for Redis `AUTH`. |
| `max-connections` | integer | `1` | Maximum number of idle pooled TCP connections kept per server. |
| `connection-timeout` | duration | `"10s"` | Timeout for connecting, for each chunk written to Redis and for each read of a reply. |

```toml
[cache]
type = "redis"
max-age = "7d"
digest = "SHA-256"
key-prefix = ":rbcs"
servers = [
    { host = "127.0.0.1", port = 6379, password = "${env:REDIS_PASSWORD:-secret}" },
]
```

### `memcache`

Requires the `memcache` Cargo feature (enabled by default). Uses the memcached
binary protocol. Keys are distributed across multiple servers with a
deterministic XOR checksum. Memcached limits keys to 250 bytes; configure
`digest` if build cache keys may exceed that limit.

| Field | Type | Default | Description |
|---|---|---|---|
| `servers` | list of tables | *(required, non-empty)* | Memcached endpoints. |
| `key-prefix` | string | none | Suffix appended to keys (`<key><key-prefix>`) before optional `digest` hashing. |

Each entry in `servers`:

| Field | Type | Default | Description |
|---|---|---|---|
| `host` | string | *(required)* | Memcached hostname or IP. |
| `port` | integer | *(required)* | Memcached TCP port. |
| `max-connections` | integer | `1` | Maximum number of idle pooled TCP connections kept per server. |
| `connection-timeout` | duration | `"10s"` | Timeout for connecting, for each memcached request/response and for each read while a response is streamed. |

```toml
[cache]
type = "memcache"
max-age = "7d"
digest = "SHA-256"
servers = [
    { host = "127.0.0.1", port = 11211, max-connections = 4, connection-timeout = "5s" },
]
```

### `s3`

Requires the `s3` Cargo feature (enabled by default). Works with AWS S3 and
S3-compatible object stores (such as Garage and MinIO) using SigV4 signing.
Expiry is stored in `x-amz-meta-expires` metadata: expired objects are treated
as misses and deleted in the background on read. Configure a bucket lifecycle
rule to clean up expired objects that are never read again.

| Field | Type | Default | Description |
|---|---|---|---|
| `bucket` | string | *(required)* | Bucket name (must be non-empty). |
| `region` | string | `"us-east-1"` | AWS region (must be non-empty). |
| `endpoint` | URL | none | Custom `http://` or `https://` S3 endpoint (uses path-style `<endpoint>/<bucket>/<object>`). When omitted, requests go to AWS virtual-hosted URL `https://<bucket>.s3.<region>.amazonaws.com`. |
| `access-key` | string | *(required)* | S3 access key ID (must be non-empty). |
| `secret-key` | string | *(required)* | S3 secret access key (must be non-empty). |
| `key-prefix` | string | none | Prefix prepended to object keys (`<key-prefix>/<key>`). Trailing `/` is trimmed. |
| `max-connections` | integer | `16` | Maximum concurrent S3 requests and idle connections per host (must be greater than `0`). |
| `connection-timeout` | duration | `"10s"` | TCP connect timeout for the S3 endpoint. |

```toml
[cache]
type = "s3"
bucket = "my-build-cache"
region = "eu-central-1"
endpoint = "http://127.0.0.1:9000"
access-key = "${env:AWS_ACCESS_KEY_ID:-minioadmin}"
secret-key = "${env:AWS_SECRET_ACCESS_KEY:-minioadmin}"
key-prefix = "rbcs"
max-age = "7d"
```

## `[tls]`

Optional. When absent, the server speaks plain HTTP. Certificates and keys must
be PEM-encoded.

TLS is provided by OpenSSL. Private keys, server certificates and client
certificate chains may use any key type, curve and signature algorithm that
OpenSSL accepts at its default security level, for example ECDSA on P-256,
P-384 or P-521, Ed25519 and RSA of at least 2048 bits, signed with SHA-2 or
SHA-3. SHA-1 and SHA-224 signatures and smaller RSA keys are refused. TLS 1.2
is the minimum protocol version.

A client chain that is refused ends the handshake with an alert such as
`unknown_ca`. The reason is only logged at debug level
(`RUST_LOG=rbcs_server=debug`) as
`connection failed: TLS handshake failed: … certificate verify failed …`.

| Field | Type | Default | Description |
|---|---|---|---|
| `cert-file` | path | *(required)* | PEM file containing the server certificate (or full chain). |
| `key-file` | path | *(required)* | PEM file containing the server private key (PKCS#8 or PKCS#1). |
| `client-ca-file` | path | none | PEM file containing CA certificates used to verify client certificates. Required for `client-certificate` authentication. |
| `require-client-certificate` | boolean | `false` | When `true` (with `client-ca-file` set), reject TLS handshakes without a valid client certificate. When `false`, clients without a certificate may connect as anonymous. |

```toml
[tls]
cert-file = "/etc/rbcs/server.pem"
key-file = "/etc/rbcs/server.key"
client-ca-file = "/etc/rbcs/ca.pem"
require-client-certificate = false
```

## `[[authentication]]`

A list of authentication mechanisms, tried in the order they are listed. An
absent or empty list (`authentication = []`) disables authentication and role
checks; all requests are allowed.

| `type` | Description | Requirements |
|---|---|---|
| `"basic"` | HTTP Basic authentication against salted SHA-256 hashes in `[[users]]`. A request without a Basic `Authorization` header has no credentials for this mechanism. | — |
| `"client-certificate"` | Extracts username and/or group from the TLS client certificate's subject X.500 name. A client presenting no certificate has no credentials for this mechanism; a certificate that fails TLS verification is rejected during the handshake. | `[tls]` with `client-ca-file` must be configured. |
| `"forwarded-client-certificate"` | Extracts username and/or group from an RFC 4514 subject DN forwarded by a reverse proxy in an HTTP header. A request without the header has no credentials for this mechanism. | `bind.trusted-proxies` must be non-empty. |

For each request the mechanisms are tried in order. The first one whose
credentials are present decides: valid credentials assign the user, while
credentials that are present but invalid — a wrong password, an unknown user,
a certificate naming an unknown user or group, a forwarded header from an
untrusted address — reject the request with `401` without trying the mechanisms
that follow. When no mechanism finds credentials, the request continues as the
`anonymous` user. If both a valid TLS client certificate and an
`Authorization` header are supplied, the mechanism listed first takes
precedence.

### Additional fields for certificate authentication

A `client-certificate` entry accepts:

- `[authentication.user-extractor]` (optional)
- `[authentication.group-extractor]` (optional)

A `forwarded-client-certificate` entry additionally accepts:

| Field | Type | Default | Description |
|---|---|---|---|
| `header-name` | string | `"X-Client-Cert-Subject-DN"` | HTTP header carrying the client certificate's subject DN. |

Each extractor table has two required fields:

| Field | Type | Description |
|---|---|---|
| `attribute-name` | string | X.500 attribute name (case-insensitive: `CN`, `O`, `OU`, `C`, `L`, `ST`, `STREET`, `SN`, `GN`, `T`, `POSTALCODE`, `DNQUALIFIER`, `PSEUDONYM`, `UID`, `DC`, `EMAIL`/`EMAILADDRESS` and their long names) or a dotted OID directly. |
| `pattern` | regex | Regular expression applied to the attribute value. Must contain at least one capture group `(...)`; the first capture group is matched against configured `[[users]]` or `[[groups]]` names. |

If an extractor matches a user or group name that is not defined in the
configuration, the request is rejected with `401`.

Nested tables such as `[authentication.user-extractor]` belong to the
`[[authentication]]` entry most recently declared above them:

```toml
[bind]
host = "0.0.0.0"
port = 8080
trusted-proxies = ["10.0.0.0/8"]

[[authentication]]
type = "basic"

[[authentication]]
type = "client-certificate"

[authentication.user-extractor]
attribute-name = "CN"
pattern = "(.*)"

[[authentication]]
type = "forwarded-client-certificate"
header-name = "X-Client-Cert-Subject-DN"

[authentication.group-extractor]
attribute-name = "O"
pattern = "(.*)"
```

## Authorization: `[[users]]`, `[anonymous]` and `[[groups]]`

Role-based access control applies whenever `authentication` lists at least one
mechanism. Requests whose resolved roles do not permit the HTTP method, or
whose cache key is outside the path prefixes granted by the user's groups,
receive `403 Forbidden`. The rate limiter runs before authorization, so a
request for a forbidden path still consumes quota.

### `[[users]]`

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | *(required)* | Unique, non-empty username. `"anonymous"` is reserved. |
| `password` | string | none | Salted SHA-256 password hash (`$sha256$<base64-salt>$<base64-digest>`), generated with `rbcs password`. Required when `"basic"` is the only configured authentication mechanism. |
| `quota` | [quota](#quotas) | none | Personal call quota for this user. Overrides any `user-quota` inherited from groups. |

### `[anonymous]`

Enables assigning roles and/or a quota to unauthenticated requests. Must be
present if any group lists `"anonymous"` in `users`.

| Field | Type | Default | Description |
|---|---|---|---|
| `quota` | [quota](#quotas) | none | Call quota for unauthenticated traffic. Applied per client IP when authentication is disabled or when a certificate matches no user/group, and as a shared anonymous bucket when falling back to the `anonymous` user under authentication. |

### `[[groups]]`

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | *(required)* | Unique, non-empty group name. |
| `roles` | list of strings | `[]` | Roles granted to members of this group (see [Roles](#roles)). |
| `users` | list of strings | `[]` | Member usernames. Every name must match a `[[users]]` entry, or `"anonymous"` when `[anonymous]` is defined. |
| `paths` | list of strings | `[]` | Cache key path prefixes accessible to members of the group. Every entry must end with `/`; otherwise configuration fails. Paths are matched after the server `path` prefix has been removed, with an optional leading `/` accepted (`/team-a/` and `team-a/` are equivalent). The paths of all groups a user belongs to are combined: if none are configured, or any is `/`, every key is allowed; otherwise the key must start with one of them, or the request receives `403`. |
| `user-quota` | [quota](#quotas) | none | Per-user quota applied to each member that does not have its own `users[].quota`. |
| `group-quota` | [quota](#quotas) | none | Cumulative quota shared by all members of the group. |

### Roles

| Role | Permitted requests |
|---|---|
| `"reader"` | `GET` and `HEAD` on a cache key |
| `"writer"` | `PUT` (and `POST`) |
| `"healthcheck"` | `GET` and `HEAD` with no key: the health check |

The server handles `GET`, `HEAD` and `PUT`; other HTTP methods return `405`
with an `Allow: GET, HEAD, PUT` header, without checking authentication. A
`GET` (or `HEAD`) on the base path, with no key, is the health check: it
answers `200` with an empty body and needs the `healthcheck` role when
authentication is enabled. Under a configured `path` prefix, the health check
lives at the base path itself.

### Quotas

Quotas are token buckets defined inline or as a sub-table:

| Field | Type | Default | Description |
|---|---|---|---|
| `calls` | integer | *(required)* | Calls replenished per `period` (must be `>= 1`). |
| `period` | duration | *(required)* | Replenishment period (must be greater than `0s`). |
| `max-available-calls` | integer | `calls` | Maximum burst capacity of the bucket. |
| `initial-available-calls` | integer | `max-available-calls` | Initial tokens when the bucket is created (must be `<= max-available-calls`). |

```toml
[[authentication]]
type = "basic"

[[users]]
name = "ci"
password = "$sha256$c29tZXNhbHQ$Z7KX"
quota = { calls = 100, period = "1s" }

[anonymous]
quota = { calls = 10, period = "60s", max-available-calls = 10, initial-available-calls = 10 }

[[groups]]
name = "readers"
roles = ["reader"]
users = ["anonymous"]

[[groups]]
name = "writers"
roles = ["reader", "writer", "healthcheck"]
users = ["ci"]
user-quota = { calls = 50, period = "1s" }
group-quota = { calls = 1000, period = "1m" }
```

## Environment variables

| Variable | Description |
|---|---|
| `RBCS_CONFIGURATION_DIR` | Directory where `rbcs-server.toml` is looked up when `-c` is not passed. |
| `RUST_LOG` | `tracing` log filter (e.g. `RUST_LOG=rbcs_server=debug,info`). Defaults to `info`. |
| `OTEL_SDK_DISABLED` | Set to `true` to disable OpenTelemetry span export when built with the `otel` feature. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | OTLP/HTTP collector endpoint (standard OpenTelemetry variable). Span export is disabled unless this or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Trace-specific OTLP/HTTP endpoint (standard OpenTelemetry variable). |
| `OTEL_SERVICE_NAME` | Service name reported in exported spans (standard OpenTelemetry variable). |

## CLI options

```bash
rbcs server [-c <CONFIG_FILE>] [-t <TIMEOUT>]
```

- `-c`, `--config-file`: path to `rbcs-server.toml`.
- `-t`, `--timeout`: exit gracefully after this duration (e.g. `30s`, `5m`).
