# tokito-mcp

**A KiCad symbol catalog as an MCP server — and a REST API on the same body.**

`tokito-mcp` packs CERN's [`kicad-symbols`](https://gitlab.com/kicad/libraries/kicad-symbols) library into a single SQLite artifact and serves it over two faces:

- **MCP** (`POST /mcp`) — streamable HTTP JSON-RPC for LLM agents.
- **REST** (`GET /v1/*`) — the same queries for humans and non-MCP clients.

The production MCP endpoint is **`https://mcp.tokito.dev/mcp`**. The page at
[mcp.tokito.dev](https://mcp.tokito.dev/) has setup steps and a live search. Tokito
Desktop uses this MCP face only: it does not call the REST routes or read a
local copy of `symbols.sqlite`. The REST face remains available for operations,
diagnostics, and independent integrations.

Both faces hit the same in-process store: ~22.7k symbols across 220+ libraries, with extends-chains resolved (a child symbol's body comes back fully merged with its parent) and FTS5-ranked search.

## Workspace

```
crates/
  symbols/   # shared lib: SQLite schema, FTS5 search, extends resolver, postcard body decode
  server/    # axum: REST routes + rmcp MCP service over /mcp
  pack/      # CLI: walk kicad-symbols → emit symbols.sqlite + manifest.json + build.log
```

The server opens the official catalog read-only; release images contain it.
Generated symbols (published DS-ViRe symbols) live only in Tokito Cloud
(tokito-api). When its URL and read token are configured, the server asks the
API for them on each request; it keeps no copy and runs no background sync. MCP
never accepts writes.

## Quick start

### Docker

```bash
docker pull ghcr.io/tokitoai/tokito-mcp:v0.2.4
docker run -p 8090:8090 ghcr.io/tokitoai/tokito-mcp:v0.2.4
curl http://localhost:8090/v1/health
```

The image bakes in `symbols.sqlite` — no volume mount needed.

### From source

Prereqs: Rust 1.88+. `sqlite3` is bundled via `rusqlite`'s `bundled` feature (no system dep).

```bash
# 1. Build the binaries
cargo build --release

# 2. Build the artifact from a checkout of CERN's kicad-symbols
git clone https://gitlab.com/kicad/libraries/kicad-symbols
cargo run --release -p tokito-mcp-pack -- \
    --src ./kicad-symbols \
    --out ./symbols.sqlite \
    --source-commit "$(git -C kicad-symbols rev-parse HEAD)"

# 3. Serve it
cargo run --release -p tokito-mcp-server -- --db ./symbols.sqlite

# 4. Smoke test
./scripts/smoke.sh
```

`scripts/smoke.sh` exercises every REST endpoint and every MCP tool against the running server. Override its base URL with `TOKITO_MCP_URL=http://host:port`. `scripts/protocol-smoke.sh` performs the smaller credential-free deploy check against an exact MCP endpoint.

## MCP face

Production endpoint: `https://mcp.tokito.dev/mcp` (streamable HTTP JSON-RPC,
`mcp-session-id` header). A local server exposes the same route at
`http://127.0.0.1:8090/mcp`.

Seven tools:

| Tool | Purpose |
|------|---------|
| `search_symbols` | Ranked search across symbol name, description, keywords (`{query, limit, lib?}`). Official and generated hits are merged by reciprocal rank fusion; see [Search ranking](#search-ranking). |
| `get_symbol` | Fetch a symbol by `{lib, name}` with its parent's body merged in |
| `list_libraries` | Enumerate the ~220 libraries in the artifact |
| `find_compatible` | Pin-count and footprint-pattern filter (`{pins, fp_pattern, query?, limit?}`) |
| `part_offer_query` | Build a distributor-search procurement hint for a catalog symbol (`{symbol_id?, lib?, name?, value?, package?, market?}`); does not return live pricing. See [`docs/BOM_OFFERS.md`](docs/BOM_OFFERS.md). |
| `resolve_by_mpn` | Resolve an exact manufacturer + MPN + package identity to its currently published generated symbol, or `{"status":"not_found"}`. |
| `get_symbol_provenance` | Fetch the DS-ViRe evidence and pipeline provenance for a generated symbol (`{lib, name}`) or an exact revision (`{revision_id}`), plus `withdrawn` (null or `{at}`) and `superseded_by`. Only an allowlist of the stored record is served: no model ids, and not who withdrew a revision or why. |

### Search ranking

`search_symbols` and `GET /v1/search` run the official FTS5 query and, when a
generated catalog is configured, tokito-api's generated search at the same
time. The generated query is reduced to plain terms first (letters, digits and
`_`; everything else separates terms). BM25 and Postgres ranks are not
comparable, so the two lists are merged by reciprocal rank fusion (k = 60): a
row at rank `r` scores `1 / (60 + r)`. Rows dedupe on `(lib, name)` and are cut
to `limit`. Each item's `score` is the negated fused value, so lower is still
better, and it is comparable only within one response. Generated rows carry
`"source": "generated"`. A `lib` filter reaches the generated catalog only when
it names a `generated:` library.

If the generated search fails or takes longer than 2 s, the official rows come
back with `"degraded": ["generated_unavailable"]`. The field is omitted when
nothing is degraded.

### Generated lookups

`get_symbol` on a `generated:` library, `resolve_by_mpn` and
`get_symbol_provenance` (and their REST twins) ask tokito-api which revision is
current, then fetch its body. Each body is checked against its content hash and
cached in memory by revision id (bounded, no expiry: a revision id always names
the same bytes). Which revision is current is never cached, and provenance is
always fetched, so a withdrawal shows at once.

If tokito-api cannot be reached or answers with an error, these calls fail:
JSON-RPC `-32603` with message `generated catalog unavailable` and
`data.code = "generated_unavailable"` on MCP, and `503`
`{"error":{"code":"generated_unavailable",...}}` on REST. They never answer
`not_found` for an outage. Without a configured API there is no generated
catalog: search returns official rows only and generated lookups answer
`not_found`.

Example client config (Claude Desktop or any MCP client supporting streamable HTTP):

```json
{
  "mcpServers": {
    "tokito": {
      "url": "https://mcp.tokito.dev/mcp"
    }
  }
}
```

### Session lifetime

Sessions are ephemeral. A disconnected or abandoned MCP session expires after
60 seconds. If a request using an old `mcp-session-id` is rejected, or the
connection/server restarts, the client must perform a fresh `initialize`,
store the newly returned session ID, send `notifications/initialized`, and
retry only work that is safe to repeat. Session IDs are not durable across
deployments.

## REST face

All under `/v1`, all JSON:

| Endpoint | Returns |
|----------|---------|
| `GET /v1/health` | `ok` |
| `GET /v1/manifest` | `{schema_version, source_commit, generator_version, symbol_count, lib_count, generated_at, generated}`. `generated` is `{configured, api_reachable, last_ok_at, degraded_total}`: whether the API is configured, the outcome of the most recent API call (`null` before the first), the time of the last successful call, and how many requests have been degraded or failed by the API since start. |
| `GET /v1/libraries` | `[{lib, symbol_count}, …]` |
| `GET /v1/libraries/:lib/symbols?limit&offset` | Paginated symbol list |
| `GET /v1/search?q=&limit=&lib=` | Merged search, as `search_symbols` (`bad_request` on an empty query, or one in FTS5 syntax with over 8 `*` prefixes or 32 terms) |
| `GET /v1/symbols/:lib/:name` | Full symbol with extends resolved (404 if missing; 503 `generated_unavailable` for a `generated:` library while tokito-api is down) |
| `GET /v1/compatible?pins=&fp_pattern=&query=&limit=` | Pin+footprint filter (`bad_request` if no filter) |
| `GET /v1/part-offer-query?symbol_id=&value=&package=&market=` | Distributor-search procurement hint for a catalog symbol; use `lib=&name=` instead of `symbol_id=` if preferred. See [`docs/BOM_OFFERS.md`](docs/BOM_OFFERS.md). |
| `GET /v1/generated/resolve?manufacturer=&mpn=&package=` | Exact generated-symbol identity resolve, as `resolve_by_mpn`. |
| `GET /v1/generated/:lib/:name/provenance` | Provenance of the current revision of a generated symbol, as `get_symbol_provenance`. |

Errors are typed: `{"error": {"code": "bad_request" | "not_found" | ..., "message": "..."}}`.

## Configuration

`tokito-mcp-server`:

| Flag | Env | Default | Purpose |
|------|-----|---------|---------|
| `--db` | `TOKITO_MCP_DB` | _(required)_ | Path to `symbols.sqlite` |
| `--generated-control-plane-url` | `TOKITO_MCP_GENERATED_CONTROL_PLANE_URL` | _(none)_ | tokito-api origin serving the generated-symbol read routes, e.g. `http://ai:8080`. Set together with the token file. Without both there is no generated catalog: search returns official rows only and generated lookups answer `not_found`. |
| `--generated-control-plane-token` | `TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN` | _(none)_ | tokito-api's read-only catalog token, sent as `Authorization: Bearer`. Surrounding whitespace is trimmed. Never printed or logged (`--help` hides the env value). Production injects it from Infisical at deploy time. |
| `--generated-control-plane-token-file` | `TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN_FILE` | _(none)_ | File holding the same token (kept for rollback compatibility). Set exactly one of the token and the token file together with the URL: startup fails if the URL has neither, if a token or file has no URL, if both are set, or if the file cannot be read. |
| `--addr` | `TOKITO_MCP_ADDR` | `127.0.0.1:8090` | Bind address |
| `--cache` | `TOKITO_MCP_CACHE` | `2048` | Per-process capacity of the resolved-symbol cache and of the generated-revision body cache |
| `--allowed-hosts` | `TOKITO_MCP_ALLOWED_HOSTS` | _(loopback only)_ | Comma-separated `Host` authorities allowed on `/mcp` (DNS-rebinding guard). Public deployments set their real host(s), e.g. `mcp.tokito.dev,mcp.tokito.dev:9443`. Empty keeps the safe loopback default. |
| `--allowed-origins` | `TOKITO_MCP_ALLOWED_ORIGINS` | _(none)_ | Comma-separated browser origins for REST CORS **and** MCP `Origin` validation, e.g. `https://app.tokito.dev`. Empty disables both. |
| `--max-sessions` | `TOKITO_MCP_MAX_SESSIONS` | `256` | Max concurrent MCP sessions; `initialize` past this is rejected so a session loop can't grow the session map / task count unbounded. |

> **Behind a reverse proxy:** set `TOKITO_MCP_ALLOWED_HOSTS` to the public host so `/mcp` accepts proxied requests directly — that's the clean alternative to rewriting the upstream `Host` header at the proxy.

## Production deployment

Tagged releases publish `ghcr.io/tokitoai/tokito-mcp:vX.Y.Z`. Production
pulls an exact release tag on the VPS and exposes it through Cloudflare Tunnel;
it never deploys `latest`. Production settings and secrets live in Infisical
and are injected at deploy time; the compose file the deploy runs is
[`deploy/production/compose.yml`](deploy/production/compose.yml) at the release
tag. The injection layout, health checks, external MCP smoke test, and rollback
procedure are in [`docs/deployment.md`](docs/deployment.md).

Tracing: `RUST_LOG=tokito_mcp_server=debug,tower_http=debug cargo run ...`.

## CI

The server pins a reviewed [RMCP revision](https://github.com/modelcontextprotocol/rust-sdk/pull/1474)
that works without Chrono. Keep the `chrono` feature disabled. Once a release
contains that change, switch back to the registry package and remove the Git
source from `deny.toml` after verifying the lockfile and rerunning CI.

Pull requests and pushes to `main` run on Buildkite (`.buildkite/pipeline.yml`):

| Check | What it checks |
|-----|----------------|
| `package + advertised version` | Workspace version matches README/Docker tag via `scripts/check-version.py` |
| `cargo fmt` | Rust formatting |
| `cargo clippy` | Lint clean (`-D warnings`) |
| `cargo test` | Unit + integration tests (including the generated-symbol tests against a stub tokito-api serving `crates/server/tests/fixtures/generated-chain.golden.json`) |
| production compose | `deploy/production/compose.yml` parses |
| Docker health + MCP smoke | Download the latest released catalog, build the image, wait for health, run `scripts/protocol-smoke.sh` (initialize, full tools/list, procurement call, generated-symbol sentinel calls) |

Release tags additionally pack the catalog, publish the container image, and cut the GitHub Release (`.buildkite/release.yml`). Only `vMAJOR.MINOR.PATCH` tags publish; a pre-release such as `v1.2.3-rc1` is rejected even though the retired GitHub Actions trigger `v*.*.*` accepted it. An hourly Buildkite schedule (`17 * * * *`, env `TASK=public-edge`) repeats the credential-free production protocol smoke against `https://mcp.tokito.dev/mcp`.

The golden file the generated-symbol tests serve must stay a byte-identical
copy of tokito-api's `crates/catalog-ingestion/tests/golden/generated-chain.golden.json`.
`scripts/check-generated-golden.sh <path-to-tokito-api-checkout>` diffs the two
and exits non-zero on any difference.

## Artifact format

`symbols.sqlite` is the immutable official catalog baked into the hosted
server image. It holds no generated symbols: those are read from tokito-api on
demand (see [Generated lookups](#generated-lookups)). MCP never touches the
ingestion database or holds writer credentials. Tokito Desktop consumes the
catalog through the hosted MCP and does not open the artifact directly.
Schema lives in
[`crates/symbols/src/schema.sql`](crates/symbols/src/schema.sql). Symbol bodies
(pins, graphics, fp_filters) are stored as compact
[postcard](https://crates.io/crates/postcard) blobs decoded lazily; an FTS5
virtual table backs `search_symbols`.

Alongside `symbols.sqlite`, `pack` writes:

- `manifest.json` — `{schema_version, source_commit, symbol_count, lib_count, generated_at, generator_version}`
- `build.log` — ingest errors, dangling `extends` references, top libraries by symbol count

## Performance notes

- The resolver caches fully-resolved (extends-merged) symbols in a bounded `moka` cache. Moka uses TinyLFU-style admission/eviction rather than strict LRU; the default `--cache 2048` covers the working set for typical agent workloads.
- FTS5 search is single-digit ms on the bundled artifact; `find_compatible` filters scale linearly in matches but cap at `limit`.
- The server is single-process with one read-only handle on the official
  catalog. Generated search adds at most 2 s, and a generated lookup at most
  4 s, of tokito-api time to a request. Production is exposed only through the
  configured Cloudflare edge at `mcp.tokito.dev`.

## Source data

The artifact is built from CERN's [`kicad-symbols`](https://gitlab.com/kicad/libraries/kicad-symbols) repository. `pack` records the source git SHA in `meta.source_commit` and stamps it into `manifest.json` so any served artifact is fully traceable to an upstream commit.

## Attribution

Catalog packs redistribute symbol data derived from the official KiCad Symbol Libraries (CC-BY-SA-4.0, with the KiCad Libraries Exception for end-user designs). See [NOTICE.md](NOTICE.md) for full attribution and license details on the KiCad-derived content served in `symbols.sqlite`.

## License

MIT — see [LICENSE](LICENSE). The bundled symbol artifact derives from upstream KiCad libraries and inherits their license terms; see [NOTICE.md](NOTICE.md) for attribution.
