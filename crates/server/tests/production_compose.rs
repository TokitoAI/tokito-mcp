//! Structure checks for `deploy/production/compose.yml`, the file the host
//! deploy script downloads at the release tag (tokito#1369). Settings and
//! secrets reach the containers from root-only env files injected at deploy
//! time; the compose file keeps structure only. Plain line checks: the file is
//! small and the workspace has no YAML crate.

use std::path::PathBuf;

fn manifest() -> String {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/production/compose.yml");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// The manifest without comment-only lines.
fn code(manifest: &str) -> String {
    manifest
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lines of a top-level section (`services:`, `networks:`) body.
fn top_level<'a>(code: &'a str, key: &str) -> Vec<&'a str> {
    let header = format!("{key}:");
    let mut lines = code.lines().skip_while(|line| *line != header).skip(1);
    let mut body = Vec::new();
    for line in &mut lines {
        if !line.is_empty() && !line.starts_with(' ') {
            break;
        }
        body.push(line);
    }
    body
}

/// Body lines of one service (two-space-indented name under `services:`).
fn service(code: &str, name: &str) -> Vec<String> {
    let header = format!("  {name}:");
    top_level(code, "services")
        .into_iter()
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("    "))
        .map(str::to_owned)
        .collect()
}

/// Entries of a service's `env_file:` list as `(path, format)`.
fn env_files(service: &[String]) -> Vec<(String, Option<String>)> {
    let mut entries = Vec::new();
    let mut inside = false;
    for line in service {
        if line == "    env_file:" {
            inside = true;
            continue;
        }
        if inside {
            if let Some(path) = line.strip_prefix("      - path: ") {
                entries.push((path.to_owned(), None));
            } else if let Some(format) = line.strip_prefix("        format: ") {
                entries.last_mut().expect("format after path").1 = Some(format.to_owned());
            } else {
                break;
            }
        }
    }
    entries
}

/// Names under a service's `environment:` map.
fn environment_keys(service: &[String]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut inside = false;
    for line in service {
        if line == "    environment:" {
            inside = true;
            continue;
        }
        if inside {
            let Some(entry) = line.strip_prefix("      ") else {
                break;
            };
            let (name, _) = entry
                .split_once(": ")
                .unwrap_or_else(|| panic!("environment entry is not NAME: value: {entry}"));
            keys.push(name.to_owned());
        }
    }
    keys
}

fn value_of<'a>(service: &'a [String], key: &str) -> Option<&'a str> {
    let prefix = format!("    {key}: ");
    service
        .iter()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
}

#[test]
fn project_is_named_and_has_exactly_the_two_services() {
    let manifest = manifest();
    let code = code(&manifest);
    assert!(code.lines().any(|line| line == "name: tokito-mcp"));
    let names: Vec<&str> = top_level(&code, "services")
        .into_iter()
        .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
        .map(|line| line.trim().trim_end_matches(':'))
        .collect();
    assert_eq!(names, ["tokito-mcp", "cloudflared"]);
}

#[test]
fn each_service_reads_exactly_one_raw_env_file() {
    let code = code(&manifest());
    assert_eq!(
        env_files(&service(&code, "tokito-mcp")),
        [("/run/tokito/env/mcp.env".to_owned(), Some("raw".to_owned()))]
    );
    assert_eq!(
        env_files(&service(&code, "cloudflared")),
        [(
            "/run/tokito/env/mcp-tunnel.env".to_owned(),
            Some("raw".to_owned())
        )]
    );
}

#[test]
fn server_environment_is_exactly_the_structural_list() {
    let code = code(&manifest());
    let server = service(&code, "tokito-mcp");
    assert_eq!(
        environment_keys(&server),
        ["TOKITO_MCP_ADDR", "TOKITO_MCP_GENERATED_CONTROL_PLANE_URL"]
    );
    assert!(server
        .iter()
        .any(|line| line == "      TOKITO_MCP_ADDR: 0.0.0.0:8090"));
    assert!(server
        .iter()
        .any(|line| line == "      TOKITO_MCP_GENERATED_CONTROL_PLANE_URL: http://ai:8080"));
    assert!(environment_keys(&service(&code, "cloudflared")).is_empty());
}

#[test]
fn no_volumes_or_bind_mounts() {
    let code = code(&manifest());
    assert!(
        !code
            .lines()
            .any(|line| line.trim_start().starts_with("volumes:")),
        "no service or top-level volumes"
    );
    for name in ["tokito-mcp", "cloudflared"] {
        for line in service(&code, name) {
            assert!(
                !line.contains("type: bind") && !line.contains("source:"),
                "{name} must not bind-mount anything: {line}"
            );
        }
    }
}

#[test]
fn no_secret_names_or_secret_interpolation_in_the_manifest() {
    let manifest = manifest();
    let code = code(&manifest);
    for forbidden in [
        "infisical-identity",
        "TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN_FILE",
        "TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN",
        "TUNNEL_TOKEN:",
        "TUNNEL_TOKEN=",
        "CLOUDFLARE_TUNNEL_TOKEN",
    ] {
        assert!(
            !code.contains(forbidden),
            "compose must not contain {forbidden:?}"
        );
    }
    // `.env` must not appear as a file at all (the comment block names
    // `mcp.env` files under /run/tokito/env, which is the only allowed form).
    for line in code.lines() {
        for token in line.split_whitespace() {
            assert!(
                !token.ends_with(".env") || token.starts_with("/run/tokito/env/"),
                "unexpected env file reference: {token}"
            );
        }
    }
    // The only interpolation is the image pin.
    let interpolations: Vec<&str> = code.lines().filter(|line| line.contains("${")).collect();
    assert_eq!(interpolations.len(), 1, "{interpolations:?}");
    assert!(interpolations[0].contains("${TOKITO_MCP_IMAGE:?"));
    // The header documents where the values live.
    for documented in [
        "tokito-prod",
        "/tokito-mcp/cloudflared",
        "sudo tokito-deploy-mcp",
        "docker restart",
    ] {
        assert!(
            manifest.contains(documented),
            "header must mention {documented:?}"
        );
    }
}

#[test]
fn server_image_is_required_and_cloudflared_is_pinned_by_tag_and_digest() {
    let code = code(&manifest());
    let server = service(&code, "tokito-mcp");
    let image = value_of(&server, "image").expect("server image");
    assert!(image.starts_with("${TOKITO_MCP_IMAGE:?"), "{image}");
    let tunnel = service(&code, "cloudflared");
    let image = value_of(&tunnel, "image").expect("cloudflared image");
    let (reference, digest) = image.split_once("@sha256:").expect("digest pin");
    assert!(reference.starts_with("cloudflare/cloudflared:"), "{image}");
    assert!(!reference.ends_with(":latest"));
    assert_eq!(digest.len(), 64, "{image}");
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn port_is_loopback_only_and_cloudflared_waits_for_health() {
    let code = code(&manifest());
    let server = service(&code, "tokito-mcp");
    assert!(server
        .iter()
        .any(|line| line == "      - \"127.0.0.1:8090:8090\""));
    let published: Vec<_> = server
        .iter()
        .filter(|line| line.contains(":8090"))
        .filter(|line| line.trim_start().starts_with("- "))
        .collect();
    assert_eq!(published.len(), 1);
    let tunnel = service(&code, "cloudflared");
    assert!(tunnel.iter().any(|line| line == "      tokito-mcp:"));
    assert!(tunnel
        .iter()
        .any(|line| line == "        condition: service_healthy"));
    assert_eq!(
        value_of(&tunnel, "command"),
        Some("tunnel --no-autoupdate run")
    );
    for name in ["tokito-mcp", "cloudflared"] {
        assert_eq!(
            value_of(&service(&code, name), "restart"),
            Some("unless-stopped")
        );
    }
}

#[test]
fn both_services_join_the_external_edge_network() {
    let code = code(&manifest());
    for name in ["tokito-mcp", "cloudflared"] {
        let body = service(&code, name);
        let at = body
            .iter()
            .position(|line| line == "    networks:")
            .unwrap_or_else(|| panic!("{name} has no networks"));
        assert_eq!(body[at + 1], "      - tokito-edge");
    }
    let networks = top_level(&code, "networks");
    assert_eq!(networks, ["  tokito-edge:", "    external: true"]);
}

/// The deploy's compose guard (tokito-infra `tokito-compose-guard`) requires
/// `cap_drop: [ALL]` on both services: without it the container keeps NET_RAW
/// and could spoof traffic on tokito-edge.
#[test]
fn both_services_drop_all_capabilities() {
    let code = code(&manifest());
    for name in ["tokito-mcp", "cloudflared"] {
        let body = service(&code, name);
        let at = body
            .iter()
            .position(|line| line == "    cap_drop:")
            .unwrap_or_else(|| panic!("{name} has no cap_drop"));
        assert_eq!(body[at + 1], "      - ALL", "{name}");
    }
}

/// The deploy's compose guard (tokito-infra `tokito-compose-guard`) refuses a
/// service without `no-new-privileges:true`.
#[test]
fn both_services_set_no_new_privileges() {
    let code = code(&manifest());
    for name in ["tokito-mcp", "cloudflared"] {
        let body = service(&code, name);
        let at = body
            .iter()
            .position(|line| line == "    security_opt:")
            .unwrap_or_else(|| panic!("{name} has no security_opt"));
        assert_eq!(body[at + 1], "      - no-new-privileges:true", "{name}");
    }
}

/// `service_healthy` needs a healthcheck: the image must define one on the
/// port the server binds.
#[test]
fn image_healthcheck_exists_for_service_healthy() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Dockerfile");
    let dockerfile = std::fs::read_to_string(path).expect("read Dockerfile");
    assert!(dockerfile.contains("HEALTHCHECK"));
    assert!(dockerfile.contains("http://localhost:8090/v1/health"));
}

/// Validate with real compose when docker is present, using a temporary copy
/// of the file whose env_file paths point into a temp dir (nothing under /run).
#[test]
fn compose_config_validates_when_docker_is_available() {
    let docker = std::process::Command::new("docker")
        .args(["compose", "version"])
        .output();
    if !docker.map(|out| out.status.success()).unwrap_or(false) {
        eprintln!("docker compose unavailable; skipping config validation");
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    for name in ["mcp.env", "mcp-tunnel.env"] {
        std::fs::write(dir.path().join(name), "").expect("write empty env file");
    }
    let rewritten = manifest().replace("/run/tokito/env", dir.path().to_str().expect("utf-8 path"));
    let file = dir.path().join("compose.yml");
    std::fs::write(&file, rewritten).expect("write compose copy");
    let output = std::process::Command::new("docker")
        .args(["compose", "-f"])
        .arg(&file)
        .args(["config", "-q"])
        .env(
            "TOKITO_MCP_IMAGE",
            "ghcr.io/tokitoai/tokito-mcp:v0.0.0@sha256:0000000000000000000000000000000000000000000000000000000000000000",
        )
        .output()
        .expect("run docker compose");
    assert!(
        output.status.success(),
        "docker compose config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
