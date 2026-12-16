# Client Configuration

The RBCS command line client (`rbcs client`) connects to servers defined as
named profiles in a TOML file (`rbcs-client.toml` by default). The schema is
strict: unknown fields and invalid values fail startup.

See [conf/rbcs-client.toml](../conf/rbcs-client.toml) for a complete commented
example.

## File discovery and interpolation

The client resolves its configuration file in this order:

1. The path passed to `rbcs client -c <path>` / `--configuration <path>`.
2. `$RBCS_CONFIGURATION_DIR/rbcs-client.toml` when `RBCS_CONFIGURATION_DIR` is
   set and non-empty.
3. `<os-config-dir>/rbcs-client.toml` (`~/.config/rbcs/rbcs-client.toml` on
   Linux).

Unlike `rbcs server`, `rbcs client` does not auto-generate a missing file.

Durations use `humantime` syntax (`"100ms"`, `"30s"`, `"1m"`). Values support
`${env:NAME}`, `${env:NAME:-default}` and `$$` interpolation (comments are left
untouched), identically to the [server configuration](server_configuration.md#value-syntax-and-interpolation).

## Profiles (`[profiles.<name>]`)

Each profile lives under `[profiles.<name>]` and is selected on the command line
with `-p <name>`.

| Field | Type | Default | Description |
|---|---|---|---|
| `base-url` | URL | *(required)* | Base `http://` or `https://` URL of the RBCS server. Keys are resolved relative to this URL, so include a trailing `/` when `base-url` contains a path prefix (for example `"https://rbcs.example.com/cache/"`). |
| `max-connections` | integer | `50` | Maximum idle pooled connections kept per host (must be greater than `0`). Also sets the concurrency of `rbcs client benchmark` (`max-connections * 5`). |
| `connection-timeout` | duration | none | TCP connect timeout. |
| `enable-compression` | boolean | `true` | Enable `gzip` and `deflate` HTTP response decompression. |

### `[profiles.<name>.authentication]`

Optional. Defaults to `type = "none"`.

| `type` | Additional fields | Description |
|---|---|---|
| `"none"` *(default)* | — | No authentication. |
| `"basic"` | `user` (string, required), `password` (string, required) | HTTP Basic authentication. |
| `"tls-client"` | `cert-file` (path, required), `key-file` (path, required) | TLS client certificate authentication using PEM-encoded certificate (chain) and private key files, in any format OpenSSL can read. |

```toml
[profiles.basic-example]
base-url = "https://rbcs.example.com/"

[profiles.basic-example.authentication]
type = "basic"
user = "build-cache-user"
password = "${env:RBCS_PASSWORD:-secret}"
```

```toml
[profiles.mtls-example]
base-url = "https://rbcs.example.com/"

[profiles.mtls-example.authentication]
type = "tls-client"
cert-file = "/etc/rbcs/client.pem"
key-file = "/etc/rbcs/client.key"
```

### `[profiles.<name>.connection]`

Optional connection timeout settings.

| Field | Type | Default | Description |
|---|---|---|---|
| `read-idle-timeout` | duration | `"60s"` | Per-request read timeout (`"0s"` disables it). |
| `idle-timeout` | duration | `"30s"` | Accepted by the schema, currently not applied. |
| `write-idle-timeout` | duration | `"60s"` | Accepted by the schema, currently not applied. |
| `request-pipelining` | boolean | `false` | Accepted by the schema, currently not applied. |

### `[profiles.<name>.retry-policy]`

Optional exponential backoff retry policy. When omitted, requests are not
retried. Retries apply to transport errors and HTTP statuses `429 Too Many
Requests`, `500 Internal Server Error` and `503 Service Unavailable`.

Each retry waits `initial-delay * exp^attempt * jitter` where `jitter` is random
in `[0.5, 1.5)`. If the server returns a numeric `Retry-After` header (in
seconds), the wait is capped at that value.

| Field | Type | Default | Description |
|---|---|---|---|
| `max-attempts` | integer | *(required)* | Total number of attempts including the initial request (must be greater than `0`). |
| `initial-delay` | duration | `"1s"` | Base delay before exponential scaling. |
| `exp` | float | `2.0` | Exponential backoff base (must be greater than `0.0`). |

```toml
[profiles.resilient]
base-url = "https://rbcs.example.com/"

[profiles.resilient.retry-policy]
max-attempts = 5
initial-delay = "500ms"
exp = 2.0
```

### `[profiles.<name>.tls-trust-store]`

Optional. When omitted, the client trusts the CA certificates of the
operating system. When set, only the certificates in the file are trusted.

| Field | Type | Default | Description |
|---|---|---|---|
| `file` | path | *(required)* | PEM file containing one or more trusted CA certificates. Always loaded when the `[tls-trust-store]` table is present. |
| `verify-server-certificate` | boolean | `true` | Set to `false` to skip server certificate verification (for testing only). |

```toml
[profiles.internal]
base-url = "https://rbcs.internal/"

[profiles.internal.tls-trust-store]
file = "/etc/rbcs/ca.pem"
verify-server-certificate = true
```

## CLI commands

```bash
rbcs client [-c <CONFIGURATION_FILE>] [-p <PROFILE>] [COMMAND]
```

Running `rbcs client` with no subcommand lists the profiles defined in the
configuration file. All subcommands require `-p <PROFILE>`.

### `get`

Fetches a cached value by key.

```bash
rbcs client -p local get -k <KEY> [-v <VALUE_FILE>]
```

- `-k`, `--key`: cache key to fetch (defaults to `""`).
- `-v`, `--value`: file to write the retrieved bytes to (defaults to stdout).

### `put`

Stores a file or stdin stream in the cache and prints the resulting URL.

```bash
rbcs client -p local put [-k <KEY>] [-i] [-t <MIME_TYPE>] [-v <VALUE_FILE>]
```

- `-k`, `--key`: cache key. When omitted, derives a stable UUID-shaped key from
  the file content, or generates a random UUID when reading from stdin.
- `-i`, `--inline`: sets `Content-Disposition: inline` so browsers display the
  entry instead of downloading it (default for files is
  `attachment; filename="<name>"`).
- `-t`, `--type`: explicit `Content-Type` header (for files, guessed from the
  filename when omitted).
- `-v`, `--value`: input file (defaults to stdin).

### `health`

Sends a `TRACE` request with a 160-byte random nonce and verifies that the
server echoes it back, printing `OK` on success.

```bash
rbcs client -p local health
```

### `benchmark`

Inserts a batch of synthetic entries and reads them back, reporting insertion
and retrieval throughput (`ops/s`) and verifying every value.

```bash
rbcs client -p local benchmark [-e <ENTRIES>] [-s <SIZE>] [-r]
```

- `-e`, `--entries`: number of entries to insert and fetch (default: `1000`).
- `-s`, `--size`: payload size of each entry in bytes (default: `4096`).
- `-r`, `--random`: fill each entry with random bytes instead of a repeated
  single byte (useful when testing with compression enabled).

Concurrency is derived from the profile's `max-connections` (`max-connections *
5`).

## Benchmarking deployments

Ready-to-use Kubernetes manifests (ConfigMap, Deployment and Service) for
benchmarking different cache backends live in [benchmark/](../benchmark/):

- [benchmark/rbcs-in-memory.yml](../benchmark/rbcs-in-memory.yml)
- [benchmark/rbcs-filesystem.yml](../benchmark/rbcs-filesystem.yml)
- [benchmark/rbcs-memcache.yml](../benchmark/rbcs-memcache.yml)

Apply a manifest, point a client profile at the exposed service, and run
`rbcs client -p <profile> benchmark -e 10000 -s 4096` (add `-r` to prevent
compression from collapsing synthetic payloads).
