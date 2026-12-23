use ai::mcp::ssh_server::{
    expand_cli_path, resolve_server_auth_header_and_prefix, run_ssh_mcp_server, SshMcpConfig,
    DEFAULT_SSH_CONNECT_TIMEOUT_SECS, DEFAULT_SSH_MAX_TIMEOUT_SECS, DEFAULT_SSH_MCP_API_KEY_ENV,
    DEFAULT_SSH_MCP_LISTEN, DEFAULT_SSH_PORT, DEFAULT_SSH_TIMEOUT_SECS,
    DEFAULT_STRICT_HOST_KEY_CHECKING,
};
use anyhow::{bail, Context, Result};
use clap::Parser;
use std::path::PathBuf;

/// Example API-key-authenticated Streamable HTTP MCP server that executes commands on a remote
/// machine over SSH using a configured private key file, username, and IP address/host.
#[derive(Debug, Parser)]
#[command(name = "ai-mcp-ssh", version, about)]
struct Cli {
    /// Path to the SSH private key file
    #[arg(short = 'i', long = "key", visible_alias = "ssh-key", value_name = "PATH")]
    key: PathBuf,

    /// Remote SSH username
    #[arg(short = 'u', long = "user", value_name = "USERNAME")]
    user: String,

    /// Remote IP address or hostname
    #[arg(short = 'H', long = "host", visible_alias = "ip", value_name = "IP_OR_HOST")]
    host: String,

    /// Remote SSH port
    #[arg(short = 'p', long = "port", default_value_t = DEFAULT_SSH_PORT)]
    port: u16,

    /// Local TCP address to listen on (MCP endpoint is served at http://<ADDR>/mcp)
    #[arg(short = 'l', long = "listen", default_value = DEFAULT_SSH_MCP_LISTEN, value_name = "ADDR")]
    listen: String,

    /// Name of the environment variable holding the required API key
    #[arg(long = "api-key-env", default_value = DEFAULT_SSH_MCP_API_KEY_ENV, value_name = "VAR")]
    api_key_env: String,

    /// Explicit API key (overrides --api-key-env; prefer --api-key-env to keep secrets out of process lists)
    #[arg(long = "api-key", value_name = "KEY")]
    api_key: Option<String>,

    /// HTTP header carrying the API key (default: Authorization)
    #[arg(long = "auth-header", value_name = "HEADER")]
    auth_header: Option<String>,

    /// Prefix expected before the API key in --auth-header (default: "Bearer " for Authorization, "" otherwise)
    #[arg(long = "auth-prefix", value_name = "PREFIX")]
    auth_prefix: Option<String>,

    /// Default remote command timeout in seconds
    #[arg(long = "timeout", default_value_t = DEFAULT_SSH_TIMEOUT_SECS, value_name = "SECS")]
    timeout: u64,

    /// Maximum allowed remote command timeout in seconds
    #[arg(long = "max-timeout", default_value_t = DEFAULT_SSH_MAX_TIMEOUT_SECS, value_name = "SECS")]
    max_timeout: u64,

    /// SSH connection timeout in seconds
    #[arg(long = "connect-timeout", default_value_t = DEFAULT_SSH_CONNECT_TIMEOUT_SECS, value_name = "SECS")]
    connect_timeout: u64,

    /// SSH StrictHostKeyChecking option (yes, accept-new, no)
    #[arg(long = "strict-host-key-checking", default_value = DEFAULT_STRICT_HOST_KEY_CHECKING, value_name = "MODE")]
    strict_host_key_checking: String,

    /// Optional explicit SSH UserKnownHostsFile path
    #[arg(long = "known-hosts", value_name = "PATH")]
    known_hosts: Option<PathBuf>,

    /// Path to the ssh client binary
    #[arg(long = "ssh-bin", default_value = "ssh", value_name = "PATH")]
    ssh_bin: PathBuf,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let api_key = match cli.api_key {
        Some(k) if !k.is_empty() => k,
        Some(_) => bail!("--api-key cannot be empty"),
        None => std::env::var(&cli.api_key_env)
            .ok()
            .filter(|v| !v.is_empty())
            .with_context(|| {
                format!(
                    "API key required: set environment variable '{}' or pass --api-key",
                    cli.api_key_env
                )
            })?,
    };

    let (auth_header, auth_prefix) = resolve_server_auth_header_and_prefix(
        cli.auth_header.as_deref(),
        cli.auth_prefix.as_deref(),
    );

    let cfg = SshMcpConfig {
        listen_addr: cli.listen,
        ssh_key_file: expand_cli_path(&cli.key),
        ssh_user: cli.user,
        ssh_host: cli.host,
        ssh_port: cli.port,
        api_key,
        auth_header,
        auth_prefix,
        default_timeout_secs: cli.timeout,
        max_timeout_secs: cli.max_timeout,
        connect_timeout_secs: cli.connect_timeout,
        strict_host_key_checking: cli.strict_host_key_checking,
        known_hosts_file: cli.known_hosts.as_deref().map(expand_cli_path),
        ssh_bin: cli.ssh_bin,
    };

    run_ssh_mcp_server(cfg)
}
