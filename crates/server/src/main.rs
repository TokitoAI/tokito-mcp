//! tokito-mcp-server CLI bootstrap. Library lives in `lib.rs`.

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use tokito_mcp_server::{
    build_app_with_config, generated_api::GeneratedApi, state::AppState, ServerConfig,
};
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

/// The control-plane bearer token. `Args` derives `Debug`, so the value lives
/// in a type whose `Debug` never shows it.
#[derive(Clone)]
struct Secret(String);

impl std::str::FromStr for Secret {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(value.to_owned()))
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Parser)]
#[command(name = "tokito-mcp-server", version)]
struct Args {
    /// Path to the symbols.sqlite artifact.
    #[arg(long, env = "TOKITO_MCP_DB")]
    db: PathBuf,

    /// tokito-api origin serving the generated-symbol read routes, e.g.
    /// `http://ai:8080`. Set together with the token (or token file); without
    /// both there is no generated catalog.
    #[arg(long, env = "TOKITO_MCP_GENERATED_CONTROL_PLANE_URL")]
    generated_control_plane_url: Option<String>,

    /// tokito-api's read-only catalog token, sent as a bearer. Production
    /// injects it through the environment at deploy time; prefer that or the
    /// token file over the command line. Mutually exclusive with the token
    /// file. Never printed or logged.
    #[arg(
        long,
        env = "TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN",
        hide_env_values = true
    )]
    generated_control_plane_token: Option<Secret>,

    /// File holding the same token (kept for rollback compatibility).
    #[arg(long, env = "TOKITO_MCP_GENERATED_CONTROL_PLANE_TOKEN_FILE")]
    generated_control_plane_token_file: Option<PathBuf>,

    /// Bind address.
    #[arg(long, default_value = "127.0.0.1:8090", env = "TOKITO_MCP_ADDR")]
    addr: String,

    /// Resolver cache capacity (resolved symbols cached per process).
    #[arg(long, default_value_t = 2048, env = "TOKITO_MCP_CACHE")]
    cache: u64,

    /// Comma-separated `Host` authorities allowed on the MCP face (DNS-rebinding
    /// guard). Empty keeps the safe default (loopback only). Public deployments
    /// set their real host(s), e.g. "mcp.tokito.dev,mcp.tokito.dev:9443".
    #[arg(long, value_delimiter = ',', env = "TOKITO_MCP_ALLOWED_HOSTS")]
    allowed_hosts: Vec<String>,

    /// Comma-separated browser origins allowed for REST CORS and MCP `Origin`
    /// validation. Empty disables both. e.g. "https://app.tokito.dev".
    #[arg(long, value_delimiter = ',', env = "TOKITO_MCP_ALLOWED_ORIGINS")]
    allowed_origins: Vec<String>,

    /// Maximum concurrent MCP sessions. `initialize` past this is rejected, so a
    /// scripted session loop can't grow the session map / task count unbounded.
    #[arg(long, default_value_t = tokito_mcp_server::DEFAULT_MAX_SESSIONS, env = "TOKITO_MCP_MAX_SESSIONS")]
    max_sessions: usize,
}

fn normalize_allowlists(args: &mut Args) {
    args.allowed_hosts.retain(|value| !value.trim().is_empty());
    args.allowed_origins
        .retain(|value| !value.trim().is_empty());
}

/// The generated API's URL and token, if configured. The token comes from the
/// environment/flag or from a file, never both; either way
/// `GeneratedApi::new` trims surrounding whitespace, so a file's trailing
/// newline and an env value behave the same.
fn generated_credentials(args: &Args) -> anyhow::Result<Option<(String, String)>> {
    let token = match (
        &args.generated_control_plane_token,
        &args.generated_control_plane_token_file,
    ) {
        (Some(_), Some(_)) => anyhow::bail!(
            "set only one of the generated control-plane token and token file, not both"
        ),
        (Some(token), None) => Some(token.0.clone()),
        (None, Some(path)) => {
            Some(std::fs::read_to_string(path).context("read generated control-plane token file")?)
        }
        (None, None) => None,
    };
    match (args.generated_control_plane_url.as_deref(), token) {
        (Some(url), Some(token)) => Ok(Some((url.to_owned(), token))),
        (None, None) => Ok(None),
        _ => anyhow::bail!(
            "generated control-plane URL and token (or token file) must be configured together"
        ),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("tokito_mcp_server=info,tower_http=info")),
        )
        .init();

    let mut args = Args::parse();
    normalize_allowlists(&mut args);
    tracing::info!(?args.db, generated_api = args.generated_control_plane_url.is_some(), addr = %args.addr, cache = args.cache, "starting tokito-mcp-server");

    let mut state = AppState::open(&args.db, args.cache)?;
    if let Some((url, token)) = generated_credentials(&args)? {
        let api = GeneratedApi::new(&url, &token, args.cache)
            .context("configure the generated-symbol API client")?;
        state = state.with_generated(api);
    } else {
        tracing::info!("no generated-symbol API configured; serving the official catalog only")
    }
    tracing::info!(
        commit = %state.manifest.source_commit,
        symbols = state.manifest.symbol_count,
        libs = state.manifest.lib_count,
        "artifact loaded"
    );

    let cfg = ServerConfig {
        allowed_hosts: (!args.allowed_hosts.is_empty()).then_some(args.allowed_hosts),
        allowed_origins: args.allowed_origins,
        max_sessions: args.max_sessions,
    };
    tracing::info!(
        allowed_hosts = ?cfg.allowed_hosts,
        allowed_origins = ?cfg.allowed_origins,
        max_sessions = cfg.max_sessions,
        "exposure config (allowed_hosts None = loopback-only default)"
    );

    let app = build_app_with_config(state, cfg).layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(&args.addr).await?;
    tracing::info!(addr = %args.addr, "listening");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_allowlist_environment_values_stay_disabled() {
        let mut args = Args::try_parse_from([
            "tokito-mcp-server",
            "--db",
            "symbols.sqlite",
            "--allowed-hosts",
            "",
            "--allowed-origins",
            "",
        ])
        .expect("parse empty compose values");
        normalize_allowlists(&mut args);
        assert!(args.allowed_hosts.is_empty());
        assert!(args.allowed_origins.is_empty());
    }

    #[test]
    fn normalization_preserves_nonempty_allowlist_entries() {
        let mut args = Args::try_parse_from([
            "tokito-mcp-server",
            "--db",
            "symbols.sqlite",
            "--allowed-hosts",
            "mcp.tokito.dev,,api.tokito.dev",
            "--allowed-origins",
            ",https://app.tokito.dev",
        ])
        .expect("parse allowlists");
        normalize_allowlists(&mut args);
        assert_eq!(args.allowed_hosts, ["mcp.tokito.dev", "api.tokito.dev"]);
        assert_eq!(args.allowed_origins, ["https://app.tokito.dev"]);
    }

    const FAKE: &str = "fake-token-value-123";

    fn parse(extra: &[&str]) -> Args {
        let mut argv = vec!["tokito-mcp-server", "--db", "symbols.sqlite"];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).expect("parse args")
    }

    fn token_file(contents: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), contents).expect("write token file");
        file
    }

    #[test]
    fn token_from_env_value_enables_the_generated_api() {
        let args = parse(&[
            "--generated-control-plane-url",
            "http://ai:8080",
            "--generated-control-plane-token",
            FAKE,
        ]);
        let (url, token) = generated_credentials(&args).unwrap().unwrap();
        assert_eq!(url, "http://ai:8080");
        assert_eq!(token, FAKE);
    }

    #[test]
    fn token_file_still_enables_the_generated_api() {
        let file = token_file(&format!("{FAKE}\n"));
        let path = file.path().to_str().unwrap();
        let args = parse(&[
            "--generated-control-plane-url",
            "http://ai:8080",
            "--generated-control-plane-token-file",
            path,
        ]);
        let (_, token) = generated_credentials(&args).unwrap().unwrap();
        assert!(GeneratedApi::new("http://ai:8080", &token, 1).is_ok());
    }

    #[test]
    fn env_and_file_tokens_with_surrounding_whitespace_are_both_accepted() {
        // GeneratedApi trims the token, so the env path matches the file path.
        for padded in [format!(" {FAKE}\n"), format!("{FAKE}\r\n")] {
            let args = parse(&[
                "--generated-control-plane-url",
                "http://ai:8080",
                "--generated-control-plane-token",
                &padded,
            ]);
            let (url, token) = generated_credentials(&args).unwrap().unwrap();
            assert!(GeneratedApi::new(&url, &token, 1).is_ok());
        }
    }

    #[test]
    fn empty_token_is_refused_by_the_client() {
        let args = parse(&[
            "--generated-control-plane-url",
            "http://ai:8080",
            "--generated-control-plane-token",
            "  ",
        ]);
        let (url, token) = generated_credentials(&args).unwrap().unwrap();
        assert!(GeneratedApi::new(&url, &token, 1).is_err());
    }

    #[test]
    fn token_and_token_file_together_are_refused() {
        let file = token_file(FAKE);
        let args = parse(&[
            "--generated-control-plane-url",
            "http://ai:8080",
            "--generated-control-plane-token",
            FAKE,
            "--generated-control-plane-token-file",
            file.path().to_str().unwrap(),
        ]);
        let error = generated_credentials(&args).unwrap_err().to_string();
        assert!(error.contains("not both"), "{error}");
        assert!(!error.contains(FAKE));
    }

    #[test]
    fn token_without_url_is_refused() {
        let args = parse(&["--generated-control-plane-token", FAKE]);
        let error = generated_credentials(&args).unwrap_err().to_string();
        assert!(error.contains("configured together"), "{error}");
        assert!(!error.contains(FAKE));
    }

    #[test]
    fn token_file_without_url_is_refused() {
        let file = token_file(FAKE);
        let args = parse(&[
            "--generated-control-plane-token-file",
            file.path().to_str().unwrap(),
        ]);
        assert!(generated_credentials(&args).is_err());
    }

    #[test]
    fn url_without_token_or_file_is_refused() {
        let args = parse(&["--generated-control-plane-url", "http://ai:8080"]);
        assert!(generated_credentials(&args).is_err());
    }

    #[test]
    fn nothing_configured_means_no_generated_api() {
        assert!(generated_credentials(&parse(&[])).unwrap().is_none());
    }

    #[test]
    fn debug_output_never_contains_the_token() {
        let args = parse(&[
            "--generated-control-plane-url",
            "http://ai:8080",
            "--generated-control-plane-token",
            FAKE,
        ]);
        let rendered = format!("{args:?}");
        assert!(!rendered.contains(FAKE), "{rendered}");
        assert!(rendered.contains("<redacted>"));
    }
}
