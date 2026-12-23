# Production deployment

Production is `https://mcp.tokito.dev/mcp`. It runs the released GHCR image on
the Tokito VPS and is exposed by a token-managed Cloudflare Tunnel. TLS
terminates at Cloudflare; the server and tunnel share only their private Compose
network. Port 8090 is published on host loopback only.

The private infrastructure repository (`tokito-infra`) remains the authority
for VPS inventory, access and the host deploy script.
`deploy/production/compose.yml` is the public service definition; the deploy
downloads it from this repository at the release tag, so it is always the file
that was reviewed with that release. It contains no credentials and no tunable
setting.

## Settings and secrets (deploy-time injection)

The containers never talk to Infisical. The root deploy script on the host
(`sudo tokito-deploy-mcp <release tag>`) fetches the values and writes them
into root-only env files on tmpfs, runs `docker compose up`, and deletes the
files again:

| Infisical path (project `tokito-prod`, env `prod`) | Env file | Keys |
|---|---|---|
| `/tokito-mcp` | `/run/tokito/env/mcp.env` | `RUST_LOG`, `TOKITO_MCP_CACHE`, `TOKITO_MCP_ALLOWED_HOSTS`, `TOKITO_MCP_ALLOWED_ORIGINS`, `TOKITO_MCP_MAX_SESSIONS`, and the secret `TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN` |
| `/tokito-mcp/cloudflared` | `/run/tokito/env/mcp-tunnel.env` | `TUNNEL_TOKEN` only |

Compose reads both files as `format: raw`, so each key becomes an environment
variable with exactly the name the code reads and `$` in a value is never
interpolated. `compose.yml` itself sets only the structural
`TOKITO_MCP_ADDR` and `TOKITO_MCP_GENERATED_CONTROL_PLANE_URL`; the one
interpolated value is `TOKITO_MCP_IMAGE`, the pinned
`ghcr.io/tokitoai/tokito-mcp:<tag>@sha256:...` reference (not a secret).
`crates/server/tests/production_compose.rs` pins this structure.

- **Change a setting or the token:** edit it in Infisical, then apply it with
  `sudo tokito-deploy-mcp <running tag>`. `docker restart` keeps the old
  values, because the env files exist only while a deploy runs.
- **Never print** `docker compose config` output or a container's
  `.Config.Env`: both contain the values.
- `TOKITO_MCP_ALLOWED_HOSTS` must hold the public Host values the server
  accepts, such as `mcp.tokito.dev`.

Generated symbols live only in Tokito Cloud (tokito-api). The server joins the
shared external `tokito-edge` network and reaches tokito-api at
`http://ai:8080` with the read-only catalog token. The server then asks the API
on each request: search runs the API's generated search alongside the official
one, and generated lookups ask the API which revision is current and fetch its
body. There is no local copy, no pack file and no background sync, so a publish
or a withdrawal shows on the next request. MCP never touches the ingestion
database or holds writer credentials. Do not expose Tokito Cloud's internal
routes or DS-ViRe through Cloudflare.

While tokito-api is unreachable, official traffic is unaffected. Searches return
official rows with `"degraded": ["generated_unavailable"]`, and generated
lookups fail with `generated_unavailable` (MCP -32603, REST 503) rather than
`not_found`. `GET /v1/manifest` reports `generated.api_reachable`,
`generated.last_ok_at` and `generated.degraded_total`.

The Cloudflare remotely managed tunnel must route hostname `mcp.tokito.dev` to
`http://tokito-mcp:8090` (the compose service name). The server allows that public `Host` through
`TOKITO_MCP_ALLOWED_HOSTS`; do not rewrite it to `localhost`. Port 8090 is also
published on host loopback only (`127.0.0.1:8090`).

GHCR images are public, so the VPS needs no registry credential. If package
visibility changes, use a read-only package token with `docker login ghcr.io`
and keep it outside this repository.

## Deploy a release

Run on the VPS as root, with the release tag to deploy:

```bash
sudo tokito-deploy-mcp <release tag>
```

The script (owned by `tokito-infra`) uses `deploy/production/compose.yml` at
that tag, injects the Infisical values as described above, and brings the stack
up. Record the deployed image digest in the deployment log. Wait until `tokito-mcp` is
`healthy`; if it is not, stop and inspect (these print no values):

```bash
docker ps --filter name=tokito-mcp
docker logs --tail=200 <container name>
docker inspect <container name> --format '{{json .State.Health}}'
```

Do not run `docker compose config` or print `.Config.Env`: they contain the
injected values.

The image healthcheck calls the installed `curl` binary against
`http://localhost:8090/v1/health`. Cloudflared starts only after this check
passes.

Release files ship with `SHA256SUMS`. After downloading a release, verify
each consumed file against that list before installing the binary or trusting
the catalog:

```bash
sha256sum -c SHA256SUMS
```

That check only proves the downloaded files match the checksums published
beside them. It is not tamper-proofing: anyone who can replace the release
assets can replace `SHA256SUMS` too.

Release images are pushed with BuildKit provenance and SBOM attestations
(`docker buildx build --provenance=true --sbom=true`). Those attestations need
no GitHub OIDC. GitHub/Sigstore attestations previously used GitHub Actions
OIDC. Buildkite Linux agents have no GitHub OIDC issuer, so new releases are
not Sigstore-attested until a signing path exists.

Release tags must be `vMAJOR.MINOR.PATCH`. The retired GitHub Actions trigger
`v*.*.*` also matched pre-release tags such as `v1.2.3-rc1`; Buildkite still
rejects those.

## Post-deploy verification

From a machine outside the VPS/network, verify DNS, edge TLS, REST health, MCP
initialization, the advertised server version, and the tool catalog:

```bash
TOKITO_MCP_EXPECTED_VERSION=0.2.4 \
  bash scripts/protocol-smoke.sh https://mcp.tokito.dev/mcp
```

The smoke test is read-only and needs no production credential. For a deeper
catalog check, run `TOKITO_MCP_URL=https://mcp.tokito.dev ./scripts/smoke.sh`.

Do not call a deployment complete until both the container healthcheck and the
external protocol smoke test pass.

The Buildkite `TASK=public-edge` schedule repeats that credential-free
production check hourly. It resolves the latest immutable release version,
verifies REST health, negotiates and closes a stateful MCP session, checks the
complete tool catalog, and calls representative official, BOM-offer, and
generated-symbol tools. A Cloudflare challenge, version drift, session break,
missing tool, or invalid response fails the Buildkite build.
Edge failures log only the HTTP status and safe `cf-ray`, `cf-mitigated`,
`server`, and content-type response headers; challenge bodies are not retained
or printed.

Cloudflare policy must allow the production `tokito/*` machine user agent on
`mcp.tokito.dev` without an interactive challenge. It must not bypass the
application's TLS, Host allowlist, Origin/CORS policy, body/time/session bounds,
or tunnel-only origin. The scheduled smoke validates observable behavior; the
private infrastructure repository remains the authority for edge configuration.

## Rollback

Keep the previous release tag and digest in the deployment log. To roll back,
run `sudo tokito-deploy-mcp <previous tag>`, wait for `tokito-mcp` to become
healthy, then run the external protocol smoke test with
`TOKITO_MCP_EXPECTED_VERSION=<previous version>`.

The official catalog is baked into each image. Rolling back the image does not
touch the generated catalog in tokito-api.

The server still accepts `TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN_FILE`, so a
release from before the token env var keeps working with a token-file
configuration; set exactly one of the two. Rolling back from 0.2.0 or later to a
0.1.x release additionally needs that release's own compose and generated
overlay: those releases refuse to start with the control-plane URL set unless
`TOKITO_MCP_GENERATED_SOURCE_DB`, `TOKITO_MCP_GENERATED_PACK_DB` and a writable
pack directory are configured too (or start without a URL, official catalog
only).

## Session lifecycle contract

MCP sessions are ephemeral. A disconnected or otherwise abandoned session is
retained for at most **60 seconds** and is then reaped. After expiry, a request
using the old `mcp-session-id` can be rejected as an unknown session.

Clients must treat that response, connection loss, or a server restart as a
signal to send a fresh MCP `initialize` request, store the new
`mcp-session-id`, send `notifications/initialized`, and retry only operations
that are safe to repeat. Clients must not assume session IDs survive a deploy
or remain valid indefinitely.
