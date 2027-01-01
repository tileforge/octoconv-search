# 🐙 OctoConv Search

Find renamed copies of library files and compare STEP parts in
[OctoConv](https://github.com/tileforge/octoconv). Core computes SHA-256
digests for every format. The optional [CAD worker](https://github.com/tileforge/octoconv-worker-cad)
extracts measurements for STEP and STP files.

Search runs inside your installation. Its PostgreSQL database holds a
disposable index of client, file, version and job IDs, leases, digests and
numeric descriptors. Source files, filenames, storage keys and user
credentials stay out of the index.

[Quick start](#quick-start) · [Ranking](#ranking) ·
[Deployment](#deployment) · [Core protocol](#core-protocol)

## Quick start

Use Docker and Rust 1.100.1 with Clippy and rustfmt. Run the following
from this checkout to test against a disposable PostgreSQL 18 database.
The test suite requires a real pgvector database and fails if it is missing.

```sh
docker run -d --rm --name octoconv-search-test \
  -p 127.0.0.1:55432:5432 \
  -e POSTGRES_DB=search -e POSTGRES_PASSWORD=localtest \
  pgvector/pgvector:pg18@sha256:63e9cea029fb69c2afb405eadc3e39e40d0619028d7745d203c04fd3352d3f2d
until docker exec octoconv-search-test pg_isready -h 127.0.0.1 -U postgres -d search; do sleep 1; done
export DATABASE_URL=postgres://postgres:localtest@127.0.0.1:55432/search
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
docker stop octoconv-search-test
unset DATABASE_URL
```

The tests exercise authenticated HTTP requests, visibility, version
changes, duplicate detection, CAD ranking, concurrent claims and recovery
from failed jobs. On Unix they also start the service, probe its socket and
check that restarts preserve active listeners and unrelated files.

## Ranking

| Mode | What the results mean |
|---|---|
| `duplicates` | Equal SHA-256 digests identify byte copies, even after a rename. |
| `size` | Rank STEP parts using physical dimensions and shape. |
| `shape` | Rank STEP parts after removing uniform scale. |

Only copies count as duplicates. Geometry scores are ranking heuristics.
Different parts can have the same measurements and score 1. A score does
not prove that parts are interchangeable.

The reference length is the cube root of volume. The 12 shape features are
the logarithms of normalized surface area and three normalized principal
moments, log solid count, square root of hole count, and the mean and
maximum of `ln(1 + length / reference_length)` for each of three hole
measurements. Area and moments are divided by the squared reference length.
Missing hole distributions contribute zeros.

Search narrows the catalog to the client's visible current versions before
computing exact pgvector L2 distances. Size mode adds the log of the
candidate-to-source length ratio as another distance component. The score
is `1 / (1 + distance)`. Byte copies come first, followed by descending
score and ascending file ID. Similar matches also report the length ratio
and candidate minus source hole count.

## Deployment

Build the non-root service image with `docker build -t octoconv-search:local .`.
The Dockerfile pins multi-architecture base images. Use a separate,
persistent PostgreSQL database with pgvector installed. On startup Search
migrates its schema and runs `CREATE EXTENSION IF NOT EXISTS vector`.
Provision the extension in advance if the application role lacks permission.

| Setting | Value |
|---|---|
| `SEARCH_TOKEN_FILE` | Path to a file containing a random bearer token shared with Core. |
| `SEARCH_SOCKET` | Optional absolute Unix socket path. When set, Search serves HTTP only on this socket. |
| `DATABASE_URL` | Optional PostgreSQL connection URL. Takes precedence over the settings below. |
| `DB_HOST`, `DB_PORT` | Database host and port. The port defaults to 5432. |
| `DB_USER`, `DB_NAME`, `DB_PASSWORD_FILE` | Database user, database name and path to a password file. |

Mount secrets read-only and make them readable by UID 65534. Keep the
database port unpublished. In Core, set `SEARCH_ENABLED=true`,
`SEARCH_VECTOR_BACKEND=pgvector` and `SEARCH_TOKEN_FILE`. Core can index
digests with the CAD worker disabled. Enable the `cad-fingerprint` worker
for geometry search.

For Standalone, set `SEARCH_SOCKET=/run/search-api/search.sock` in Search
and `SEARCH_URL=unix:///run/search-api/search.sock` in Core. Use a dedicated
volume at `/run/search-api`, owned by UID 65534 with mode `0700`. Mount it
read-write in Search and read-only in Core, both running as UID 65534.
Search creates the socket with mode `0600` and refuses a directory writable
by other users. On restart it replaces a stale socket only if the connection
is refused. The health check uses the same socket.

With `SEARCH_SOCKET` unset, Search listens on HTTP port 8080. Use
`SEARCH_URL=http://127.0.0.1:8080` for a local Core in the same network
namespace. For remote access, put an HTTPS reverse proxy in front of Search
and set Core's `SEARCH_URL` to its HTTPS endpoint. Keep port 8080 private.

`GET /healthz` checks database connectivity and returns 503 during a storage
outage. The image runs this probe with `octoconv-search healthcheck`.
`GET /metrics` requires the shared bearer and exports aggregate Prometheus
gauges for files, hashes and fingerprints.

## Core protocol

Core authenticates each POST under `/v1/clients/{client_uuid}/` with
`Authorization: Bearer <token>` and sends `application/json`. Requests are
limited to 256 KiB. The `files` array holds up to 1,000 unique IDs, each with
a version UUID and a Boolean `step` flag. Core supplies the client UUID and
enforces user visibility before a query and again when returning results.

| Endpoint | Behavior |
|---|---|
| `claim` | Reconcile the **entire** current catalog in one transaction and lease at most one item for 180 seconds. An empty catalog removes all entries. Never send a page or a partial scan. Use `cad: false` for hashing alone. |
| `complete` | Submit the ID, version and lease plus the work result. Omit absent values. Returns 204 on success and 409 for stale leases. Omitting the digest preserves an existing hash. |
| `query` | Supply the source ID and version, mode, limit from 1 to 20 and the visible files. The source is excluded from matches. The `indexed` count includes the source when ready for the chosen mode. |
| `forget` | Remove one ID and version. Safe to repeat. |
| `reset` | Send `{}` to clear this client's derived index and allow a rebuild. Safe to repeat. |

A completion uses `retry_seconds` equal to 0 on success, 2 with a pending
job ID, 30 on a transient failure or −1 after terminal failure. Omit
`job_id` to clear a pending job. A terminal CAD failure leaves existing
digests searchable. The query reports `ready`, `indexing` for missing
measurements, or `unavailable` for terminal or unsupported inputs.

The optional `fingerprint` object is limited to 64 KiB. Schema 1 requires
all fields in this example.

```json
{
  "schema_version": 1,
  "volume_mm3": 12000,
  "area_mm2": 6400,
  "solids": 1,
  "moments_mm2": [50, 100, 120],
  "holes": [{"diameter_mm": 3, "depth_mm": 9, "offset_mm": 14}]
}
```

Use finite positive values up to 10³⁰ mm³ for volume, 10²⁰ mm² for area and
mass-normalized central moments in ascending order, and 10¹⁰ mm for hole
lengths. The offset is the distance from the hole midpoint to the center of
mass and may be zero. Supply 1 to 10,000 solids and at most 256 holes.
