pub mod ssh_server;

use crate::isolate::config::{expand_tilde, BackendKind};
use crate::isolate::credentials::SeedCopy;
use crate::isolate::runner::{
    is_statically_blocked_ipv4, is_statically_blocked_ipv6, ExtraMount, HostContext,
    InvocationOverrides,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Container path where the host MCP tunnel socket directory and helper script are bind-mounted.
pub const MCP_SOCKET_CONTAINER_DIR: &str = "/run/isolate-mcp";

/// Container path to the staged Node.js loopback-to-Unix-socket tunnel helper script.
pub const MCP_TUNNEL_SCRIPT_CONTAINER_PATH: &str = "/run/isolate-mcp/mcp-tunnel.js";

/// Relative path under `$HOME` where `agy` reads its MCP server configuration.
pub const AGY_MCP_CONFIG_REL_PATH: &str = ".gemini/config/mcp_config.json";

/// Default relative path under `$HOME` where `pi` reads its user-level MCP server configuration.
pub const PI_MCP_CONFIG_REL_PATH: &str = ".pi/agent/mcp.json";

/// Resolves the host/container path where `pi` reads its user-level `mcp.json`, honoring
/// `PI_CODING_AGENT_DIR` when set and non-empty.
pub fn pi_mcp_config_path(ctx: &HostContext) -> PathBuf {
    if let Some(dir) = ctx
        .env_vars
        .get("PI_CODING_AGENT_DIR")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        expand_tilde(dir, &ctx.home).join("mcp.json")
    } else {
        ctx.home.join(PI_MCP_CONFIG_REL_PATH)
    }
}

/// Default HTTP header carrying the API key for MCP servers.
pub const DEFAULT_MCP_AUTH_HEADER: &str = "Authorization";

/// Default prefix prepended to the API key when `auth_header` is `Authorization`.
pub const DEFAULT_MCP_AUTH_PREFIX: &str = "Bearer ";

/// First container-local loopback port allocated for tunneled MCP servers inside Docker containers.
pub const MCP_TUNNEL_BASE_PORT: u16 = 19100;

/// Maximum safe byte length for Unix domain socket paths (`sockaddr_un.sun_path` is 108 bytes on Linux).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

const TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

static MCP_STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Node.js TCP-to-Unix-socket forwarder staged into `/run/isolate-mcp/mcp-tunnel.js` so isolated
/// Docker containers with `block_local_network: true` can reach configured host-local or private
/// HTTP MCP servers over loopback `127.0.0.1:<port>` without opening general host/LAN network access.
pub const MCP_TUNNEL_SCRIPT: &str = r#"#!/usr/bin/env node
'use strict';

const fs = require('fs');
const net = require('net');

const readyFile = process.argv[2];
const specs = process.argv.slice(3);

if (!readyFile || specs.length === 0) {
  process.stderr.write('mcp-tunnel: usage: mcp-tunnel.js <ready-file> <port>:<socket-path>...\n');
  process.exit(1);
}

let remaining = specs.length;
const servers = [];

for (const spec of specs) {
  const sep = spec.indexOf(':');
  if (sep <= 0) {
    process.stderr.write(`mcp-tunnel: invalid spec '${spec}'\n`);
    process.exit(1);
  }
  const port = Number.parseInt(spec.slice(0, sep), 10);
  const socketPath = spec.slice(sep + 1);
  if (!Number.isInteger(port) || port <= 0 || port > 65535 || !socketPath) {
    process.stderr.write(`mcp-tunnel: invalid spec '${spec}'\n`);
    process.exit(1);
  }

  const server = net.createServer((client) => {
    const upstream = net.createConnection({ path: socketPath });
    const cleanup = () => {
      client.destroy();
      upstream.destroy();
    };
    client.on('error', cleanup);
    upstream.on('error', cleanup);
    client.pipe(upstream);
    upstream.pipe(client);
  });

  server.on('error', (err) => {
    process.stderr.write(`mcp-tunnel: failed listening on 127.0.0.1:${port}: ${err.message}\n`);
    process.exit(1);
  });

  server.listen(port, '127.0.0.1', () => {
    remaining -= 1;
    if (remaining === 0) {
      fs.writeFileSync(readyFile, 'ready\n');
    }
  });

  servers.push(server);
}

function shutdown() {
  for (const s of servers) {
    try {
      s.close();
    } catch (_) {}
  }
  process.exit(0);
}

process.on('SIGTERM', shutdown);
process.on('SIGINT', shutdown);
"#;

/// Single MCP server entry declared under `mcp_servers:` in `project.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Unique identifier for this MCP server (key in `mcp_config.json`).
    pub name: String,
    /// Streamable HTTP endpoint URL (e.g. `https://mcp.example.com/mcp` or `http://127.0.0.1:8765/mcp`).
    pub url: String,
    /// Name of the host environment variable holding the API key when `ai swarm` is invoked.
    pub api_key_env: String,
    /// HTTP header used to carry the API key (default: `"Authorization"`).
    #[serde(default)]
    pub auth_header: Option<String>,
    /// Prefix prepended to the API key in `auth_header` (defaults to `"Bearer "` when
    /// `auth_header` is `"Authorization"` or omitted, and `""` when another header is specified).
    #[serde(default)]
    pub auth_prefix: Option<String>,
    /// Optional extra static HTTP headers sent alongside the authentication header.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Optional human-readable description shown to agents (never include secrets here).
    #[serde(default)]
    pub description: Option<String>,
}

/// Non-secret metadata about a configured MCP server surfaced in agent prompts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerPromptInfo {
    pub name: String,
    pub url: String,
    pub description: Option<String>,
}

/// Container-side loopback TCP port forwarded to a mounted host Unix domain socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTunnelSpec {
    pub local_port: u16,
    pub socket_path: PathBuf,
}

/// Parsed HTTP or HTTPS URL components for validation and host-proxy routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

impl ParsedHttpUrl {
    /// Host address to dial from the host machine when tunneling (maps wildcard bind addresses to loopback).
    pub fn connect_host(&self) -> &str {
        match self.host.as_str() {
            "0.0.0.0" => "127.0.0.1",
            "::" => "::1",
            other => other,
        }
    }

    /// Rewrites this URL to point at container loopback `127.0.0.1:<local_port>` preserving scheme and path.
    pub fn rewritten_loopback_url(&self, local_port: u16) -> String {
        format!(
            "{}://127.0.0.1:{}{}",
            self.scheme, local_port, self.path_and_query
        )
    }
}

/// Validated MCP server with its API key resolved from the host environment and routing decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMcpServer {
    pub name: String,
    pub original_url: String,
    pub container_url: String,
    pub parsed_url: ParsedHttpUrl,
    pub api_key_env: String,
    pub api_key: String,
    pub auth_header: String,
    pub auth_prefix: String,
    pub extra_headers: BTreeMap<String, String>,
    pub description: Option<String>,
    pub tunnel_port: Option<u16>,
}

impl ResolvedMcpServer {
    /// Full HTTP header value for authentication (`<auth_prefix><api_key>`).
    pub fn auth_header_value(&self) -> String {
        format!("{}{}", self.auth_prefix, self.api_key)
    }

    /// Non-secret summary for agent prompts.
    pub fn prompt_info(&self) -> McpServerPromptInfo {
        McpServerPromptInfo {
            name: self.name.clone(),
            url: self.original_url.clone(),
            description: self.description.clone(),
        }
    }
}

/// Validates an MCP server name (safe identifier for `mcp_config.json` and logs).
pub fn validate_mcp_server_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("MCP server name cannot be empty");
    }
    if trimmed != name
        || trimmed == "."
        || trimmed == ".."
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        bail!(
            "invalid MCP server name '{}': must contain only ASCII letters, digits, '-', '_', or '.' (and cannot be '.' or '..')",
            name
        );
    }
    Ok(())
}

/// Validates a POSIX environment variable name (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn validate_env_var_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("environment variable name cannot be empty");
    }
    let bytes = name.as_bytes();
    let first_ok = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
    let rest_ok = bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if !first_ok || !rest_ok {
        bail!(
            "invalid environment variable name '{}': must match [A-Za-z_][A-Za-z0-9_]*",
            name
        );
    }
    Ok(())
}

/// Validates an HTTP header name (RFC 7230 token characters).
pub fn validate_http_header_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("HTTP header name cannot be empty");
    }
    let valid = name.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    });
    if !valid {
        bail!(
            "invalid HTTP header name '{}': contains disallowed characters",
            name
        );
    }
    Ok(())
}

fn validate_http_header_value_fragment(label: &str, value: &str) -> Result<()> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        bail!("{label} cannot contain CR, LF, or NUL bytes");
    }
    Ok(())
}

/// Parses and validates an `http://` or `https://` URL without embedded userinfo.
pub fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("MCP server URL cannot be empty");
    }
    if trimmed != raw
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        bail!("invalid MCP server URL '{}': contains whitespace or control characters", raw);
    }

    let (scheme, default_port, after_scheme) = if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http".to_string(), 80u16, rest)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https".to_string(), 443u16, rest)
    } else {
        bail!(
            "invalid MCP server URL '{}': must start with 'http://' or 'https://'",
            raw
        );
    };

    let (authority, path_and_query) = match after_scheme.find(['/', '?', '#']) {
        Some(idx) => {
            let (auth, tail) = after_scheme.split_at(idx);
            // Strip fragment if any.
            let tail = tail.split('#').next().unwrap_or("");
            let normalized = if tail.is_empty() {
                "/".to_string()
            } else if tail.starts_with('?') {
                format!("/{tail}")
            } else {
                tail.to_string()
            };
            (auth, normalized)
        }
        None => (after_scheme, "/".to_string()),
    };

    if authority.is_empty() {
        bail!("invalid MCP server URL '{}': missing host", raw);
    }
    if authority.contains('@') {
        bail!(
            "invalid MCP server URL '{}': embedded credentials (userinfo@) are not allowed; use api_key_env instead",
            raw
        );
    }

    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            bail!(
                "invalid MCP server URL '{}': unclosed IPv6 bracket in host",
                raw
            );
        };
        let ip_part = &after_open[..close_idx];
        let rest = &after_open[close_idx + 1..];
        if ip_part.is_empty() || ip_part.parse::<std::net::Ipv6Addr>().is_err() {
            bail!("invalid MCP server URL '{}': invalid IPv6 host '[{}]'", raw, ip_part);
        }
        let port = if rest.is_empty() {
            default_port
        } else if let Some(port_str) = rest.strip_prefix(':') {
            parse_port(raw, port_str)?
        } else {
            bail!("invalid MCP server URL '{}': unexpected characters after IPv6 host", raw);
        };
        (ip_part.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, port_str)) if !h.contains(':') => {
                if h.is_empty() {
                    bail!("invalid MCP server URL '{}': missing host before port", raw);
                }
                (h.to_string(), parse_port(raw, port_str)?)
            }
            Some(_) => {
                bail!(
                    "invalid MCP server URL '{}': IPv6 literal must be enclosed in brackets (e.g. http://[::1]:8765/mcp)",
                    raw
                );
            }
            None => (authority.to_string(), default_port),
        }
    };

    if host.is_empty() || host.starts_with('.') || host.ends_with("..") {
        bail!("invalid MCP server URL '{}': invalid host '{}'", raw, host);
    }

    Ok(ParsedHttpUrl {
        scheme,
        host,
        port,
        path_and_query,
    })
}

fn parse_port(raw_url: &str, port_str: &str) -> Result<u16> {
    let port: u16 = port_str.parse().with_context(|| {
        format!(
            "invalid MCP server URL '{}': invalid port '{}'",
            raw_url, port_str
        )
    })?;
    if port == 0 {
        bail!("invalid MCP server URL '{}': port cannot be 0", raw_url);
    }
    Ok(port)
}

/// Computes the effective `(auth_header, auth_prefix)` for an MCP server configuration.
pub fn effective_auth_header_and_prefix(cfg: &McpServerConfig) -> (String, String) {
    let header = cfg
        .auth_header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MCP_AUTH_HEADER)
        .to_string();
    let prefix = match &cfg.auth_prefix {
        Some(p) => p.clone(),
        None => {
            if header.eq_ignore_ascii_case(DEFAULT_MCP_AUTH_HEADER) {
                DEFAULT_MCP_AUTH_PREFIX.to_string()
            } else {
                String::new()
            }
        }
    };
    (header, prefix)
}

/// Validates a list of `McpServerConfig` entries from `project.yaml`.
pub fn validate_mcp_servers(servers: &[McpServerConfig], source_label: &str) -> Result<()> {
    let mut seen_names = BTreeSet::new();
    for srv in servers {
        validate_mcp_server_name(&srv.name).with_context(|| {
            format!("invalid MCP server name '{}' in {}", srv.name, source_label)
        })?;
        if !seen_names.insert(srv.name.clone()) {
            bail!(
                "duplicate MCP server name '{}' in {}",
                srv.name,
                source_label
            );
        }
        parse_http_url(&srv.url).with_context(|| {
            format!("invalid URL for MCP server '{}' in {}", srv.name, source_label)
        })?;
        validate_env_var_name(&srv.api_key_env).with_context(|| {
            format!(
                "invalid api_key_env '{}' for MCP server '{}' in {}",
                srv.api_key_env, srv.name, source_label
            )
        })?;
        let (auth_header, auth_prefix) = effective_auth_header_and_prefix(srv);
        validate_http_header_name(&auth_header).with_context(|| {
            format!(
                "invalid auth_header '{}' for MCP server '{}' in {}",
                auth_header, srv.name, source_label
            )
        })?;
        validate_http_header_value_fragment("auth_prefix", &auth_prefix).with_context(|| {
            format!(
                "invalid auth_prefix for MCP server '{}' in {}",
                srv.name, source_label
            )
        })?;
        for (k, v) in &srv.headers {
            validate_http_header_name(k).with_context(|| {
                format!(
                    "invalid header name '{}' for MCP server '{}' in {}",
                    k, srv.name, source_label
                )
            })?;
            validate_http_header_value_fragment(&format!("header '{k}'"), v).with_context(|| {
                format!(
                    "invalid header value for '{}' on MCP server '{}' in {}",
                    k, srv.name, source_label
                )
            })?;
            if k.eq_ignore_ascii_case(&auth_header) {
                bail!(
                    "MCP server '{}' in {} sets static header '{}' which conflicts with auth_header '{}'",
                    srv.name,
                    source_label,
                    k,
                    auth_header
                );
            }
        }
    }
    Ok(())
}

/// Returns `true` if `host` refers to the local loopback interface.
pub fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "0.0.0.0"
        || lower == "::"
    {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback() || v4.is_unspecified(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback() || v6.is_unspecified(),
        Err(_) => false,
    }
}

fn ip_is_blocked_by_local_firewall(ip: IpAddr, host_non_private_ips: &[IpAddr]) -> bool {
    if host_non_private_ips.contains(&ip) {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => is_statically_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_statically_blocked_ipv6(v6),
    }
}

/// Determines whether an MCP server URL must be tunneled from the container via the host-side
/// Unix domain socket proxy.
pub fn should_tunnel_mcp_url(
    parsed: &ParsedHttpUrl,
    backend: BackendKind,
    block_local_network: bool,
    host_non_private_ips: &[IpAddr],
) -> bool {
    if backend != BackendKind::Docker {
        return false;
    }
    // Inside Docker, loopback (`localhost` / `127.0.0.1` / `::1`) is always the container's own
    // loopback namespace, never the host's. Always tunnel loopback URLs on Docker.
    if is_loopback_host(&parsed.host) {
        return true;
    }
    if !block_local_network {
        return false;
    }
    let lower = parsed.host.to_ascii_lowercase();
    if lower == "host.docker.internal"
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        return ip_is_blocked_by_local_firewall(ip, host_non_private_ips);
    }
    // Check if the host resolves this hostname to a private/local/host IP that the container
    // firewall would block.
    if let Ok(addrs) = (parsed.host.as_str(), parsed.port).to_socket_addrs() {
        for addr in addrs {
            if ip_is_blocked_by_local_firewall(addr.ip(), host_non_private_ips) {
                return true;
            }
        }
    }
    false
}

/// Resolves all configured MCP servers against the host environment, verifying every required
/// `api_key_env` is present and non-empty and determining whether each endpoint requires host tunneling.
pub fn resolve_mcp_servers(
    servers: &[McpServerConfig],
    ctx: &HostContext,
    backend: BackendKind,
    block_local_network: bool,
) -> Result<Vec<ResolvedMcpServer>> {
    validate_mcp_servers(servers, "project configuration")?;

    let mut resolved = Vec::with_capacity(servers.len());
    let mut next_tunnel_port = MCP_TUNNEL_BASE_PORT;

    for srv in servers {
        let parsed = parse_http_url(&srv.url)?;
        let api_key = ctx
            .env_vars
            .get(&srv.api_key_env)
            .filter(|v| !v.is_empty())
            .cloned()
            .with_context(|| {
                format!(
                    "MCP server '{}' requires host environment variable '{}' to be set and non-empty",
                    srv.name, srv.api_key_env
                )
            })?;
        validate_http_header_value_fragment(
            &format!("API key from environment variable '{}'", srv.api_key_env),
            &api_key,
        )?;

        let (auth_header, auth_prefix) = effective_auth_header_and_prefix(srv);
        let needs_tunnel = should_tunnel_mcp_url(
            &parsed,
            backend,
            block_local_network,
            &ctx.host_non_private_ips,
        );
        let (tunnel_port, container_url) = if needs_tunnel {
            let port = next_tunnel_port;
            next_tunnel_port = next_tunnel_port
                .checked_add(1)
                .context("too many tunneled MCP servers configured")?;
            (Some(port), parsed.rewritten_loopback_url(port))
        } else {
            (None, srv.url.clone())
        };

        let description = srv
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        resolved.push(ResolvedMcpServer {
            name: srv.name.clone(),
            original_url: srv.url.clone(),
            container_url,
            parsed_url: parsed,
            api_key_env: srv.api_key_env.clone(),
            api_key,
            auth_header,
            auth_prefix,
            extra_headers: srv.headers.clone(),
            description,
            tunnel_port,
        });
    }

    Ok(resolved)
}

/// Builds the JSON content for `~/.gemini/config/mcp_config.json`, preserving any existing
/// non-empty host MCP servers while inserting/updating the resolved project MCP servers.
pub fn build_mcp_config_json(
    existing_raw: Option<&str>,
    servers: &[ResolvedMcpServer],
) -> Result<String> {
    let mut root = match existing_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match serde_json::from_str::<JsonValue>(raw) {
            Ok(JsonValue::Object(map)) => map,
            _ => JsonMap::new(),
        },
        None => JsonMap::new(),
    };

    let mut mcp_servers = match root.remove("mcpServers") {
        Some(JsonValue::Object(map)) => map,
        _ => JsonMap::new(),
    };

    for srv in servers {
        let mut headers = JsonMap::new();
        for (k, v) in &srv.extra_headers {
            headers.insert(k.clone(), JsonValue::String(v.clone()));
        }
        headers.insert(
            srv.auth_header.clone(),
            JsonValue::String(srv.auth_header_value()),
        );

        let mut entry = JsonMap::new();
        entry.insert(
            "serverUrl".to_string(),
            JsonValue::String(srv.container_url.clone()),
        );
        entry.insert("headers".to_string(), JsonValue::Object(headers));
        entry.insert("disabled".to_string(), JsonValue::Bool(false));

        mcp_servers.insert(srv.name.clone(), JsonValue::Object(entry));
    }

    root.insert("mcpServers".to_string(), JsonValue::Object(mcp_servers));
    let mut out = serde_json::to_string_pretty(&JsonValue::Object(root))
        .context("failed to serialize mcp_config.json")?;
    out.push('\n');
    Ok(out)
}

/// Builds the JSON content for Pi's `~/.pi/agent/mcp.json` (or `$PI_CODING_AGENT_DIR/mcp.json`),
/// preserving any existing host MCP servers while inserting/updating the resolved project MCP
/// servers using Pi's native schema (`url`, `headers`, `enabled`, optional `description`).
pub fn build_pi_mcp_config_json(
    existing_raw: Option<&str>,
    servers: &[ResolvedMcpServer],
) -> Result<String> {
    let mut root = match existing_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match serde_json::from_str::<JsonValue>(raw) {
            Ok(JsonValue::Object(map)) => map,
            _ => JsonMap::new(),
        },
        None => JsonMap::new(),
    };

    let mut mcp_servers = match root.remove("mcpServers") {
        Some(JsonValue::Object(map)) => map,
        _ => JsonMap::new(),
    };

    for srv in servers {
        let mut headers = JsonMap::new();
        for (k, v) in &srv.extra_headers {
            headers.insert(k.clone(), JsonValue::String(v.clone()));
        }
        headers.insert(
            srv.auth_header.clone(),
            JsonValue::String(srv.auth_header_value()),
        );

        let mut entry = JsonMap::new();
        entry.insert(
            "url".to_string(),
            JsonValue::String(srv.container_url.clone()),
        );
        entry.insert("headers".to_string(), JsonValue::Object(headers));
        entry.insert("enabled".to_string(), JsonValue::Bool(true));
        if let Some(desc) = srv
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.insert(
                "description".to_string(),
                JsonValue::String(desc.to_string()),
            );
        }

        mcp_servers.insert(srv.name.clone(), JsonValue::Object(entry));
    }

    root.insert("mcpServers".to_string(), JsonValue::Object(mcp_servers));
    let mut out = serde_json::to_string_pretty(&JsonValue::Object(root))
        .context("failed to serialize Pi mcp.json")?;
    out.push('\n');
    Ok(out)
}

/// Interpolates Pi-style environment variable placeholders (`${VAR}` and `$env:VAR`) in `raw`
/// using `env_vars`. Unset variables are left intact. Returns `(result, changed)`.
pub fn interpolate_pi_mcp_string(
    raw: &str,
    env_vars: &BTreeMap<String, String>,
) -> (String, bool) {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut changed = false;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            if raw[i..].starts_with("${") {
                if let Some(rel_end) = raw[i + 2..].find('}') {
                    let var = &raw[i + 2..i + 2 + rel_end];
                    if !var.is_empty() && validate_env_var_name(var).is_ok() {
                        if let Some(val) = env_vars.get(var) {
                            out.push_str(val);
                            changed = true;
                            i += 2 + rel_end + 1;
                            continue;
                        }
                    }
                }
            } else if raw[i..].starts_with("$env:") {
                let var_start = i + 5;
                let mut var_end = var_start;
                while var_end < bytes.len()
                    && (bytes[var_end].is_ascii_alphanumeric() || bytes[var_end] == b'_')
                {
                    var_end += 1;
                }
                if var_end > var_start {
                    let var = &raw[var_start..var_end];
                    if validate_env_var_name(var).is_ok() {
                        if let Some(val) = env_vars.get(var) {
                            out.push_str(val);
                            changed = true;
                            i = var_end;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = raw[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, changed)
}

/// A host-configured Pi `mcp.json` HTTP MCP server that needs a host-side Unix-socket TCP tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiHostMcpTunnel {
    pub name: String,
    pub original_url: String,
    pub container_url: String,
    pub parsed_url: ParsedHttpUrl,
    pub tunnel_port: u16,
}

/// Result of inspecting the host's `~/.pi/agent/mcp.json` for passthrough interpolation and tunneling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPiHostMcp {
    pub transformed_json: String,
    pub tunnels: Vec<PiHostMcpTunnel>,
    pub summary_lines: Vec<String>,
}

/// Inspects the host's Pi `mcp.json` (`~/.pi/agent/mcp.json` or `$PI_CODING_AGENT_DIR/mcp.json`),
/// interpolating any `${VAR}` / `$env:VAR` header or env placeholders from `ctx.env_vars` and
/// planning host-side Unix-socket TCP tunnels for loopback/private/host-blocked HTTP URLs.
///
/// Returns `Ok(None)` if the host file does not exist or requires no transformation/tunneling.
pub fn resolve_host_pi_mcp_passthrough(
    ctx: &HostContext,
    backend: BackendKind,
    block_local_network: bool,
    start_tunnel_port: u16,
    exclude_names: &BTreeSet<String>,
) -> Result<Option<ResolvedPiHostMcp>> {
    let host_path = pi_mcp_config_path(ctx);
    let Ok(raw) = fs::read_to_string(&host_path) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Ok(JsonValue::Object(mut root)) = serde_json::from_str::<JsonValue>(trimmed) else {
        return Ok(None);
    };
    let Some(JsonValue::Object(mut mcp_servers)) = root.remove("mcpServers") else {
        return Ok(None);
    };

    let mut modified = false;
    let mut next_tunnel_port = start_tunnel_port;
    let mut tunnels = Vec::new();
    let mut summary_lines = Vec::new();

    for (name, val) in mcp_servers.iter_mut() {
        if exclude_names.contains(name) {
            continue;
        }
        let Some(obj) = val.as_object_mut() else {
            continue;
        };
        if obj.get("enabled") == Some(&JsonValue::Bool(false))
            || obj.get("disabled") == Some(&JsonValue::Bool(true))
        {
            continue;
        }

        let mut entry_interpolated = false;
        if let Some(JsonValue::Object(headers)) = obj.get_mut("headers") {
            for hv in headers.values_mut() {
                if let Some(s) = hv.as_str() {
                    let (interp, changed) = interpolate_pi_mcp_string(s, &ctx.env_vars);
                    if changed {
                        *hv = JsonValue::String(interp);
                        modified = true;
                        entry_interpolated = true;
                    }
                }
            }
        }
        if let Some(JsonValue::Object(env_obj)) = obj.get_mut("env") {
            for ev in env_obj.values_mut() {
                if let Some(s) = ev.as_str() {
                    let (interp, changed) = interpolate_pi_mcp_string(s, &ctx.env_vars);
                    if changed {
                        *ev = JsonValue::String(interp);
                        modified = true;
                        entry_interpolated = true;
                    }
                }
            }
        }

        if let Some(raw_url) = obj.get("url").and_then(JsonValue::as_str).map(str::to_string) {
            let (effective_url, url_changed) = interpolate_pi_mcp_string(&raw_url, &ctx.env_vars);
            if url_changed {
                obj.insert("url".to_string(), JsonValue::String(effective_url.clone()));
                modified = true;
                entry_interpolated = true;
            }
            if let Ok(parsed) = parse_http_url(&effective_url) {
                if should_tunnel_mcp_url(
                    &parsed,
                    backend,
                    block_local_network,
                    &ctx.host_non_private_ips,
                ) {
                    let port = next_tunnel_port;
                    next_tunnel_port = next_tunnel_port
                        .checked_add(1)
                        .context("too many tunneled MCP servers configured")?;
                    let container_url = parsed.rewritten_loopback_url(port);
                    obj.insert("url".to_string(), JsonValue::String(container_url.clone()));
                    modified = true;
                    tunnels.push(PiHostMcpTunnel {
                        name: name.clone(),
                        original_url: effective_url.clone(),
                        container_url,
                        parsed_url: parsed,
                        tunnel_port: port,
                    });
                    summary_lines.push(format!(
                        "{} -> {} (host pi mcp.json, tunneled via 127.0.0.1:{})",
                        name, raw_url, port
                    ));
                } else if entry_interpolated {
                    summary_lines.push(format!(
                        "{} -> {} (host pi mcp.json, direct)",
                        name, raw_url
                    ));
                }
            }
        } else if entry_interpolated {
            summary_lines.push(format!("{} (host pi mcp.json, stdio env passthrough)", name));
        }
    }

    if !modified && tunnels.is_empty() {
        return Ok(None);
    }

    root.insert("mcpServers".to_string(), JsonValue::Object(mcp_servers));
    let mut transformed_json = serde_json::to_string_pretty(&JsonValue::Object(root))
        .context("failed to serialize transformed Pi mcp.json")?;
    transformed_json.push('\n');

    Ok(Some(ResolvedPiHostMcp {
        transformed_json,
        tunnels,
        summary_lines,
    }))
}

/// Computes the next available container loopback tunnel port after `servers`.
pub fn next_mcp_tunnel_port(servers: &[ResolvedMcpServer]) -> u16 {
    servers
        .iter()
        .filter_map(|s| s.tunnel_port)
        .max()
        .map(|p| p.saturating_add(1))
        .unwrap_or(MCP_TUNNEL_BASE_PORT)
}

/// Renders the non-secret prompt section informing agents of pre-configured MCP servers.
pub fn render_mcp_prompt_section(servers: &[McpServerPromptInfo]) -> String {
    if servers.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## Configured MCP Servers\n\
         The following MCP servers are pre-configured and authenticated for your session (do NOT ask for API keys or modify MCP config files such as `mcp_config.json` / `mcp.json`; call their tools directly):\n",
    );
    for srv in servers {
        match srv.description.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(desc) => out.push_str(&format!("- `{}` (`{}`): {}\n", srv.name, srv.url, desc)),
            None => out.push_str(&format!("- `{}` (`{}`)\n", srv.name, srv.url)),
        }
    }
    out.push('\n');
    out
}

/// Computes a short private staging directory path under `$XDG_RUNTIME_DIR` (or temp dir) so
/// Unix domain socket paths stay comfortably under Linux's 108-byte `sun_path` limit.
pub fn allocate_mcp_staging_dir_path(ctx: &HostContext) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() & 0xffff_ffff) as u32)
        .unwrap_or(0);
    let seq = MCP_STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir_name = format!("ai-m-{:x}-{:x}-{:x}", std::process::id(), nanos, seq);

    let xdg_base = ctx
        .env_vars
        .get("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir());

    for base in xdg_base
        .into_iter()
        .chain(std::iter::once(std::env::temp_dir()))
        .chain(std::iter::once(PathBuf::from("/tmp")))
    {
        let candidate = base.join(&dir_name);
        if candidate.join("s/99.sock").as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return candidate;
        }
    }

    PathBuf::from("/tmp").join(dir_name)
}

/// Dry-run MCP forwarding plan (never writes secret files or opens sockets).
#[derive(Debug, Clone)]
pub struct McpDryRunPlan {
    pub sockets_dir: Option<PathBuf>,
    pub tunnels: Vec<McpTunnelSpec>,
    pub prompt_servers: Vec<McpServerPromptInfo>,
    pub summary_lines: Vec<String>,
}

impl McpDryRunPlan {
    /// Applies non-secret mount, tunnel, and prompt metadata to `overrides` for `--dry-run`.
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if let Some(ref sock_dir) = self.sockets_dir {
            overrides.extra_mounts.push(ExtraMount {
                source: sock_dir.clone(),
                target: PathBuf::from(MCP_SOCKET_CONTAINER_DIR),
                readonly: false,
            });
            overrides.mcp_tunnels.extend(self.tunnels.iter().cloned());
        }
        overrides
            .mcp_servers
            .extend(self.prompt_servers.iter().cloned());
    }
}

/// Builds a non-mutating `--dry-run` plan for resolved MCP servers without exposing API key values.
pub fn plan_mcp_forwarding_dry_run(
    servers: &[ResolvedMcpServer],
    ctx: &HostContext,
) -> McpDryRunPlan {
    plan_mcp_forwarding_dry_run_with_pi_host(servers, None, ctx)
}

/// Like [`plan_mcp_forwarding_dry_run`], also including any host-configured Pi `mcp.json`
/// passthrough tunnels and non-secret summaries.
pub fn plan_mcp_forwarding_dry_run_with_pi_host(
    servers: &[ResolvedMcpServer],
    host_pi_mcp: Option<&ResolvedPiHostMcp>,
    ctx: &HostContext,
) -> McpDryRunPlan {
    if servers.is_empty() && host_pi_mcp.is_none() {
        return McpDryRunPlan {
            sockets_dir: None,
            tunnels: Vec::new(),
            prompt_servers: Vec::new(),
            summary_lines: Vec::new(),
        };
    }

    let placeholder_dir = allocate_mcp_staging_dir_path(ctx);
    let mut tunnels = Vec::new();
    let mut prompt_servers = Vec::new();
    let mut summary_lines = Vec::new();
    let mut next_sock_idx = 0usize;

    for srv in servers {
        prompt_servers.push(srv.prompt_info());
        if let Some(local_port) = srv.tunnel_port {
            let container_sock =
                PathBuf::from(format!("{MCP_SOCKET_CONTAINER_DIR}/{next_sock_idx}.sock"));
            next_sock_idx += 1;
            tunnels.push(McpTunnelSpec {
                local_port,
                socket_path: container_sock.clone(),
            });
            summary_lines.push(format!(
                "{} -> {} (tunneled via {} -> 127.0.0.1:{}, auth header '{}', key from ${})",
                srv.name,
                srv.original_url,
                container_sock.display(),
                local_port,
                srv.auth_header,
                srv.api_key_env
            ));
        } else {
            summary_lines.push(format!(
                "{} -> {} (direct, auth header '{}', key from ${})",
                srv.name, srv.original_url, srv.auth_header, srv.api_key_env
            ));
        }
    }

    if let Some(pi_host) = host_pi_mcp {
        for tun in &pi_host.tunnels {
            let container_sock =
                PathBuf::from(format!("{MCP_SOCKET_CONTAINER_DIR}/{next_sock_idx}.sock"));
            next_sock_idx += 1;
            tunnels.push(McpTunnelSpec {
                local_port: tun.tunnel_port,
                socket_path: container_sock,
            });
        }
        summary_lines.extend(pi_host.summary_lines.iter().cloned());
    }

    let sockets_dir = (!tunnels.is_empty()).then(|| placeholder_dir.join("s"));
    McpDryRunPlan {
        sockets_dir,
        tunnels,
        prompt_servers,
        summary_lines,
    }
}

/// RAII guard owning the private staged `mcp_config.json` (for `agy`), `pi_mcp.json` (for `pi`),
/// and any running host-side Unix-socket TCP tunnel proxies for configured MCP servers.
/// Automatically shuts down proxies and removes all temporary secret files when dropped.
pub struct StagedMcpServers {
    staging_dir: Option<PathBuf>,
    config_file: Option<PathBuf>,
    target_config_path: Option<PathBuf>,
    pi_config_file: Option<PathBuf>,
    target_pi_config_path: Option<PathBuf>,
    pi_target_in_home: bool,
    sockets_dir: Option<PathBuf>,
    tunnels: Vec<McpTunnelSpec>,
    prompt_servers: Vec<McpServerPromptInfo>,
    summary_lines: Vec<String>,
    shutdown: Arc<AtomicBool>,
    host_socket_paths: Vec<PathBuf>,
    listener_threads: Vec<thread::JoinHandle<()>>,
}

impl StagedMcpServers {
    /// Applies the staged MCP config copies (`mcp_config.json` for `agy` and `mcp.json` for `pi`),
    /// any tunnel mount/specs, and non-secret prompt metadata to `overrides` so every container
    /// launched from it receives MCP access automatically.
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if let (Some(src), Some(tgt)) = (&self.config_file, &self.target_config_path) {
            overrides.extra_copies.push(SeedCopy {
                source: src.clone(),
                target: tgt.clone(),
                restrict_mode: true,
            });
        }
        if let (Some(src), Some(tgt)) = (&self.pi_config_file, &self.target_pi_config_path) {
            if self.pi_target_in_home {
                overrides.extra_copies.push(SeedCopy {
                    source: src.clone(),
                    target: tgt.clone(),
                    restrict_mode: true,
                });
            } else {
                overrides.extra_mounts.push(ExtraMount {
                    source: src.clone(),
                    target: tgt.clone(),
                    readonly: true,
                });
            }
        }
        if let Some(ref sock_dir) = self.sockets_dir {
            overrides.extra_mounts.push(ExtraMount {
                source: sock_dir.clone(),
                target: PathBuf::from(MCP_SOCKET_CONTAINER_DIR),
                readonly: false,
            });
            overrides.mcp_tunnels.extend(self.tunnels.iter().cloned());
        }
        overrides
            .mcp_servers
            .extend(self.prompt_servers.iter().cloned());
    }

    /// Path to the staged `0600` `mcp_config.json` on the host (for `agy`).
    pub fn staged_config_path(&self) -> &Path {
        self.config_file
            .as_deref()
            .or(self.pi_config_file.as_deref())
            .expect("StagedMcpServers always stages at least one MCP config file")
    }

    /// Path to the staged `0600` Pi `mcp.json` on the host, if staged.
    pub fn staged_pi_config_path(&self) -> Option<&Path> {
        self.pi_config_file.as_deref()
    }

    /// Host directory containing tunnel sockets and `mcp-tunnel.js`, if tunneling is active.
    pub fn sockets_dir(&self) -> Option<&Path> {
        self.sockets_dir.as_deref()
    }

    /// Non-secret summary lines safe for logging (never contain API key values).
    pub fn summary_lines(&self) -> &[String] {
        &self.summary_lines
    }
}

impl Drop for StagedMcpServers {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for sock in &self.host_socket_paths {
            let _ = UnixStream::connect(sock);
        }
        for handle in self.listener_threads.drain(..) {
            let _ = handle.join();
        }
        if let Some(dir) = self.staging_dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn write_private_mcp_file(path: &Path, content: &str) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| {
            format!(
                "failed to create staged MCP config file '{}'",
                path.display()
            )
        })?;
    f.write_all(content.as_bytes()).with_context(|| {
        format!(
            "failed to write staged MCP config file '{}'",
            path.display()
        )
    })?;
    f.flush()?;
    Ok(())
}

/// Stages `mcp_config.json` (for `agy`) and `pi_mcp.json` (for `pi`) with resolved API keys into
/// a private `0700` host directory (`0600` files) and starts host-side Unix-socket TCP forwarders
/// for any MCP servers that require tunneling.
pub fn prepare_mcp_forwarding(
    servers: &[ResolvedMcpServer],
    ctx: &HostContext,
) -> Result<Option<StagedMcpServers>> {
    prepare_mcp_forwarding_with_pi_host(servers, None, ctx)
}

/// Like [`prepare_mcp_forwarding`], also applying any host-configured Pi `mcp.json` passthrough
/// transformations and host-side Unix-socket TCP tunnels.
pub fn prepare_mcp_forwarding_with_pi_host(
    servers: &[ResolvedMcpServer],
    host_pi_mcp: Option<&ResolvedPiHostMcp>,
    ctx: &HostContext,
) -> Result<Option<StagedMcpServers>> {
    if servers.is_empty() && host_pi_mcp.is_none() {
        return Ok(None);
    }

    let staging_dir = allocate_mcp_staging_dir_path(ctx);
    fs::create_dir_all(&staging_dir).with_context(|| {
        format!(
            "failed to create private MCP staging directory '{}'",
            staging_dir.display()
        )
    })?;
    fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "failed to restrict permissions on MCP staging directory '{}'",
            staging_dir.display()
        )
    })?;

    let setup_result: Result<StagedMcpServers> = (|| {
        let (config_file, target_config_path) = if !servers.is_empty() {
            let host_mcp_config_path = ctx.home.join(AGY_MCP_CONFIG_REL_PATH);
            let existing_raw = fs::read_to_string(&host_mcp_config_path).ok();
            let json_content = build_mcp_config_json(existing_raw.as_deref(), servers)?;
            let cfg_file = staging_dir.join("mcp_config.json");
            write_private_mcp_file(&cfg_file, &json_content)?;
            (Some(cfg_file), Some(host_mcp_config_path))
        } else {
            (None, None)
        };

        let target_pi_path = pi_mcp_config_path(ctx);
        let pi_json_content = if !servers.is_empty() {
            let existing_pi_raw = match host_pi_mcp {
                Some(pi_host) => Some(pi_host.transformed_json.clone()),
                None => fs::read_to_string(&target_pi_path).ok(),
            };
            build_pi_mcp_config_json(existing_pi_raw.as_deref(), servers)?
        } else {
            host_pi_mcp
                .expect("host_pi_mcp is Some when servers is empty")
                .transformed_json
                .clone()
        };
        let pi_cfg_file = staging_dir.join("pi_mcp.json");
        write_private_mcp_file(&pi_cfg_file, &pi_json_content)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let mut sockets_dir: Option<PathBuf> = None;
        let mut tunnels = Vec::new();
        let mut host_socket_paths = Vec::new();
        let mut listener_threads = Vec::new();
        let mut prompt_servers = Vec::new();
        let mut summary_lines = Vec::new();

        let needs_any_tunnel = servers.iter().any(|s| s.tunnel_port.is_some())
            || host_pi_mcp.is_some_and(|h| !h.tunnels.is_empty());
        if needs_any_tunnel {
            let sdir = staging_dir.join("s");
            fs::create_dir_all(&sdir).with_context(|| {
                format!(
                    "failed to create MCP tunnel socket directory '{}'",
                    sdir.display()
                )
            })?;
            fs::set_permissions(&sdir, fs::Permissions::from_mode(0o700))?;

            let script_path = sdir.join("mcp-tunnel.js");
            fs::write(&script_path, MCP_TUNNEL_SCRIPT.as_bytes()).with_context(|| {
                format!(
                    "failed to write MCP tunnel helper script '{}'",
                    script_path.display()
                )
            })?;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
            sockets_dir = Some(sdir);
        }

        let mut next_sock_idx = 0usize;
        for srv in servers {
            prompt_servers.push(srv.prompt_info());
            if let Some(local_port) = srv.tunnel_port {
                let sdir = sockets_dir
                    .as_ref()
                    .expect("sockets_dir initialized when tunnel_port is Some");
                let sock_idx = next_sock_idx;
                next_sock_idx += 1;
                let host_sock = sdir.join(format!("{sock_idx}.sock"));
                let container_sock =
                    PathBuf::from(format!("{MCP_SOCKET_CONTAINER_DIR}/{sock_idx}.sock"));

                let listener = UnixListener::bind(&host_sock).with_context(|| {
                    format!(
                        "failed to bind MCP proxy Unix socket '{}'",
                        host_sock.display()
                    )
                })?;
                fs::set_permissions(&host_sock, fs::Permissions::from_mode(0o660))?;

                let target_host = srv.parsed_url.connect_host().to_string();
                let target_port = srv.parsed_url.port;
                let shutdown_flag = Arc::clone(&shutdown);
                let handle = thread::spawn(move || {
                    run_unix_to_tcp_tunnel_loop(listener, target_host, target_port, shutdown_flag);
                });

                host_socket_paths.push(host_sock);
                listener_threads.push(handle);
                tunnels.push(McpTunnelSpec {
                    local_port,
                    socket_path: container_sock.clone(),
                });
                summary_lines.push(format!(
                    "{} -> {} (tunneled via {} -> 127.0.0.1:{}, auth header '{}', key from ${})",
                    srv.name,
                    srv.original_url,
                    container_sock.display(),
                    local_port,
                    srv.auth_header,
                    srv.api_key_env
                ));
            } else {
                summary_lines.push(format!(
                    "{} -> {} (direct, auth header '{}', key from ${})",
                    srv.name, srv.original_url, srv.auth_header, srv.api_key_env
                ));
            }
        }

        if let Some(pi_host) = host_pi_mcp {
            for tun in &pi_host.tunnels {
                let sdir = sockets_dir
                    .as_ref()
                    .expect("sockets_dir initialized when pi_host has tunnels");
                let sock_idx = next_sock_idx;
                next_sock_idx += 1;
                let host_sock = sdir.join(format!("{sock_idx}.sock"));
                let container_sock =
                    PathBuf::from(format!("{MCP_SOCKET_CONTAINER_DIR}/{sock_idx}.sock"));

                let listener = UnixListener::bind(&host_sock).with_context(|| {
                    format!(
                        "failed to bind MCP proxy Unix socket '{}'",
                        host_sock.display()
                    )
                })?;
                fs::set_permissions(&host_sock, fs::Permissions::from_mode(0o660))?;

                let target_host = tun.parsed_url.connect_host().to_string();
                let target_port = tun.parsed_url.port;
                let shutdown_flag = Arc::clone(&shutdown);
                let handle = thread::spawn(move || {
                    run_unix_to_tcp_tunnel_loop(listener, target_host, target_port, shutdown_flag);
                });

                host_socket_paths.push(host_sock);
                listener_threads.push(handle);
                tunnels.push(McpTunnelSpec {
                    local_port: tun.tunnel_port,
                    socket_path: container_sock,
                });
            }
            summary_lines.extend(pi_host.summary_lines.iter().cloned());
        }

        let canonical_home = fs::canonicalize(&ctx.home).unwrap_or_else(|_| ctx.home.clone());
        let pi_target_in_home =
            target_pi_path.starts_with(&ctx.home) || target_pi_path.starts_with(&canonical_home);

        Ok(StagedMcpServers {
            staging_dir: Some(staging_dir.clone()),
            config_file,
            target_config_path,
            pi_config_file: Some(pi_cfg_file),
            target_pi_config_path: Some(target_pi_path),
            pi_target_in_home,
            sockets_dir,
            tunnels,
            prompt_servers,
            summary_lines,
            shutdown,
            host_socket_paths,
            listener_threads,
        })
    })();

    match setup_result {
        Ok(staged) => Ok(Some(staged)),
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_dir);
            Err(err)
        }
    }
}

fn run_unix_to_tcp_tunnel_loop(
    listener: UnixListener,
    target_host: String,
    target_port: u16,
    shutdown: Arc<AtomicBool>,
) {
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(unix_stream) = incoming else {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let host = target_host.clone();
        thread::spawn(move || {
            let _ = proxy_unix_to_tcp(unix_stream, &host, target_port);
        });
    }
}

fn proxy_unix_to_tcp(unix_stream: UnixStream, target_host: &str, target_port: u16) -> io::Result<()> {
    let addrs: Vec<_> = (target_host, target_port).to_socket_addrs()?.collect();
    let mut tcp_stream = None;
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, TUNNEL_CONNECT_TIMEOUT) {
            Ok(s) => {
                tcp_stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let tcp_stream = match tcp_stream {
        Some(s) => s,
        None => {
            return Err(last_err.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("failed to resolve {target_host}:{target_port}"),
                )
            }));
        }
    };
    let _ = tcp_stream.set_nodelay(true);

    let mut unix_read = unix_stream.try_clone()?;
    let mut unix_write = unix_stream;
    let mut tcp_read = tcp_stream.try_clone()?;
    let mut tcp_write = tcp_stream;

    let t = thread::spawn(move || {
        let _ = io::copy(&mut tcp_read, &mut unix_write);
        let _ = unix_write.shutdown(Shutdown::Write);
    });

    let _ = io::copy(&mut unix_read, &mut tcp_write);
    let _ = tcp_write.shutdown(Shutdown::Write);
    let _ = t.join();
    Ok(())
}
