# Production deployment

Production is `https://mcp.tokito.dev/mcp`. It runs the released GHCR image on
the Tokito VPS and is exposed by a token-managed Cloudflare Tunnel. TLS
terminates at Cloudflare; the server and tunnel share only their private Compose
network. No host port is required.

The private infrastructure repository remains the authority for VPS inventory
and access. `deploy/production/compose.yml` is the public, reproducible service
definition and contains no credentials.

## Required configuration

On the VPS, keep the deployment in `/opt/tokito-mcp`:

```text
/opt/tokito-mcp/
  compose.yml
  compose.generated.yml
  .env
```

Copy `deploy/production/compose.yml` and `.env.example`, then set:

- `TOKITO_MCP_IMAGE`: an exact release tag such as
  `ghcr.io/tokitoai/tokito-mcp:v0.1.11`. Do not deploy `latest`.
- `TOKITO_MCP_ALLOWED_HOSTS`: the public Host values the server accepts, such
  as `mcp.tokito.dev`.
- `CLOUDFLARED_IMAGE`: the operator-approved cloudflared version **and digest**,
  for example `cloudflare/cloudflared:<version>@sha256:<digest>`.
- `CLOUDFLARE_TUNNEL_TOKEN`: the tunnel token from Cloudflare Zero Trust. This
  is the only production secret in this stack.
- `TOKITO_MCP_MAX_SESSIONS` and `RUST_LOG`: optional operational tuning.

Generated symbols live only in Tokito Cloud (tokito-api). To serve them, join
the shared private `tokito-edge` network and give the server tokito-api's URL
and its dedicated read-only catalog-token file. The server then asks the API on
each request: search runs the API's generated search alongside the official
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

Enable it by copying `deploy/production/compose.generated.yml`, setting
`TOKITO_GENERATED_CONTROL_PLANE_URL` and `TOKITO_CATALOG_SYNC_TOKEN_FILE`, and
adding the override to every Compose command:

```bash
docker compose -f compose.yml -f compose.generated.yml config --quiet
docker compose -f compose.yml -f compose.generated.yml up -d
```

Create the external `tokito-edge` network once and keep the token file mode
`0600`. Set `.env` to mode `0600`; never commit it. The Cloudflare remotely managed
tunnel must route hostname `mcp.tokito.dev` to `http://server:8090`. The server
allows that public `Host` through `TOKITO_MCP_ALLOWED_HOSTS`; do not rewrite it
to `localhost`.

GHCR images are public, so the VPS needs no registry credential. If package
visibility changes, use a read-only package token with `docker login ghcr.io`
and keep it outside this repository.

## Deploy a release

Run from `/opt/tokito-mcp`:

```bash
set -euo pipefail
chmod 600 .env
docker compose config --quiet
docker compose pull
docker image inspect "$(awk -F= '/^TOKITO_MCP_IMAGE=/{print $2}' .env)" \
  --format '{{index .RepoDigests 0}}'
docker compose up -d --remove-orphans
docker compose ps
```

Record the resolved server digest in the deployment log. Wait until `server`
is `healthy`; if it is not, stop and inspect:

```bash
docker compose ps
docker compose logs --tail=200 server cloudflared
docker inspect "$(docker compose ps -q server)" \
  --format '{{json .State.Health}}'
```

The image healthcheck calls the installed `curl` binary against
`http://localhost:8090/v1/health`. Cloudflared starts only after this check
passes.

Before deploying, verify the immutable image's GitHub/Sigstore build
provenance against this repository:

```bash
gh attestation verify \
  oci://ghcr.io/tokitoai/tokito-mcp:<release-tag> \
  --repo TokitoAI/tokito-mcp
```

Release files are attested individually. After downloading a release, verify
each consumed file before trusting `SHA256SUMS` or installing the binary:

```bash
gh attestation verify ./tokito-mcp-server-linux-x86_64 \
  --repo TokitoAI/tokito-mcp
gh attestation verify ./symbols.sqlite --repo TokitoAI/tokito-mcp
```

Attestations use GitHub Actions OIDC with short-lived Sigstore certificates;
there is no long-lived signing key in repository or VPS secrets.

## Post-deploy verification

From a machine outside the VPS/network, verify DNS, edge TLS, REST health, MCP
initialization, the advertised server version, and the tool catalog:

```bash
TOKITO_MCP_EXPECTED_VERSION=0.1.11 \
  bash scripts/protocol-smoke.sh https://mcp.tokito.dev/mcp
```

The smoke test is read-only and needs no production credential. For a deeper
catalog check, run `TOKITO_MCP_URL=https://mcp.tokito.dev ./scripts/smoke.sh`.

Do not call a deployment complete until both the container healthcheck and the
external protocol smoke test pass.

The `public edge smoke` workflow repeats that credential-free production check
hourly from a GitHub-hosted machine client. It resolves the latest immutable
release version, verifies REST health, negotiates and closes a stateful MCP
session, checks the complete tool catalog, and calls representative official,
BOM-offer, and generated-symbol tools. A Cloudflare challenge, version drift,
session break, missing tool, or invalid response fails visibly in Actions.
Edge failures log only the HTTP status and safe `cf-ray`, `cf-mitigated`,
`server`, and content-type response headers; challenge bodies are not retained
or printed.

Cloudflare policy must allow the production `tokito/*` machine user agent on
`mcp.tokito.dev` without an interactive challenge. It must not bypass the
application's TLS, Host allowlist, Origin/CORS policy, body/time/session bounds,
or tunnel-only origin. The scheduled smoke validates observable behavior; the
private infrastructure repository remains the authority for edge configuration.

## Rollback

Keep the previous release tag and digest in the deployment log. To roll back:

1. Set `TOKITO_MCP_IMAGE` in `.env` to the previous `vX.Y.Z` tag (or, during an
   incident, its recorded digest).
2. Run `docker compose pull server`.
3. Run `docker compose up -d --no-deps server`.
4. Wait for `server` to become healthy.
5. Run the external protocol smoke test with
   `TOKITO_MCP_EXPECTED_VERSION=<previous version>`.

The official catalog is baked into each image and the server is read-only.
Rolling back the image does not touch the generated catalog in tokito-api.

Rolling back from 0.1.11 or later to a 0.1.x release also needs the 0.1.x
generated overlay: those releases refuse to start with the control-plane URL
set unless `TOKITO_MCP_GENERATED_SOURCE_DB`, `TOKITO_MCP_GENERATED_PACK_DB` and
a writable pack directory are configured too. Restore that release's
`compose.generated.yml`, or start it without the overlay (official catalog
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
