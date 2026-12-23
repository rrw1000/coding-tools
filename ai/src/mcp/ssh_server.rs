use crate::mcp::{
    validate_http_header_name, DEFAULT_MCP_AUTH_HEADER, DEFAULT_MCP_AUTH_PREFIX,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default listen address for `ai-mcp-ssh` (loopback only for safety).
pub const DEFAULT_SSH_MCP_LISTEN: &str = "127.0.0.1:8765";

/// Default environment variable read by `ai-mcp-ssh` for its API key.
pub const DEFAULT_SSH_MCP_API_KEY_ENV: &str = "AI_MCP_SSH_API_KEY";

/// Default SSH port.
pub const DEFAULT_SSH_PORT: u16 = 22;

/// Default remote command execution timeout in seconds.
pub const DEFAULT_SSH_TIMEOUT_SECS: u64 = 60;

/// Default maximum allowed remote command execution timeout in seconds.
pub const DEFAULT_SSH_MAX_TIMEOUT_SECS: u64 = 300;

/// Default SSH connection timeout in seconds.
pub const DEFAULT_SSH_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Default SSH `StrictHostKeyChecking` policy.
pub const DEFAULT_STRICT_HOST_KEY_CHECKING: &str = "accept-new";

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_STREAM_CAPTURE_BYTES: usize = 512 * 1024;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration for the example SSH Streamable HTTP MCP server (`ai-mcp-ssh`).
#[derive(Debug, Clone)]
pub struct SshMcpConfig {
    pub listen_addr: String,
    pub ssh_key_file: PathBuf,
    pub ssh_user: String,
    pub ssh_host: String,
    pub ssh_port: u16,
    pub api_key: String,
    pub auth_header: String,
    pub auth_prefix: String,
    pub default_timeout_secs: u64,
    pub max_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub strict_host_key_checking: String,
    pub known_hosts_file: Option<PathBuf>,
    pub ssh_bin: PathBuf,
}

impl SshMcpConfig {
    /// Validates all fields before binding the HTTP listener.
    pub fn validate(&self) -> Result<()> {
        if self.listen_addr.trim().is_empty() {
            bail!("listen address cannot be empty");
        }
        if !self.ssh_key_file.is_file() {
            bail!(
                "SSH key file '{}' does not exist or is not a regular file",
                self.ssh_key_file.display()
            );
        }
        validate_ssh_target_component("SSH username", &self.ssh_user)?;
        validate_ssh_target_component("SSH host/IP", &self.ssh_host)?;
        if self.ssh_port == 0 {
            bail!("SSH port must be >= 1");
        }
        if self.api_key.is_empty() {
            bail!("API key cannot be empty");
        }
        if self.api_key.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            bail!("API key cannot contain CR, LF, or NUL bytes");
        }
        validate_http_header_name(&self.auth_header)?;
        if self
            .auth_prefix
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            bail!("auth_prefix cannot contain CR, LF, or NUL bytes");
        }
        if self.default_timeout_secs == 0 {
            bail!("default timeout must be at least 1 second");
        }
        if self.max_timeout_secs < self.default_timeout_secs {
            bail!("max timeout must be >= default timeout");
        }
        if self.connect_timeout_secs == 0 {
            bail!("connect timeout must be at least 1 second");
        }
        match self.strict_host_key_checking.as_str() {
            "yes" | "accept-new" | "no" => {}
            other => bail!(
                "invalid strict_host_key_checking '{}': expected 'yes', 'accept-new', or 'no'",
                other
            ),
        }
        Ok(())
    }

    fn expected_auth_value(&self) -> String {
        format!("{}{}", self.auth_prefix, self.api_key)
    }

    /// Builds the `ssh` CLI argument list for executing `remote_command`.
    pub fn build_ssh_args(&self, remote_command: &str) -> Vec<String> {
        let mut args = vec![
            "-i".to_string(),
            self.ssh_key_file.to_string_lossy().into_owned(),
            "-o".to_string(),
            "IdentitiesOnly=yes".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            format!("ConnectTimeout={}", self.connect_timeout_secs),
            "-o".to_string(),
            format!("StrictHostKeyChecking={}", self.strict_host_key_checking),
        ];
        if let Some(kh) = &self.known_hosts_file {
            args.push("-o".to_string());
            args.push(format!("UserKnownHostsFile={}", kh.display()));
        }
        args.push("-p".to_string());
        args.push(self.ssh_port.to_string());
        args.push(format!("{}@{}", self.ssh_user, self.ssh_host));
        args.push("--".to_string());
        args.push(remote_command.to_string());
        args
    }
}

fn validate_ssh_target_component(label: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("{label} cannot be empty");
    }
    if trimmed != value
        || trimmed.starts_with('-')
        || trimmed.contains('@')
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        bail!(
            "invalid {label} '{}': must not start with '-' or contain '@', whitespace, or control characters",
            value
        );
    }
    Ok(())
}

/// Computes the default auth header/prefix pair for `ai-mcp-ssh`.
pub fn resolve_server_auth_header_and_prefix(
    auth_header: Option<&str>,
    auth_prefix: Option<&str>,
) -> (String, String) {
    let header = auth_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MCP_AUTH_HEADER)
        .to_string();
    let prefix = match auth_prefix {
        Some(p) => p.to_string(),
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

/// Result of executing a command over SSH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshExecResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Executes `remote_command` via `ssh` using `cfg` and enforcing `timeout`.
pub fn execute_ssh_command(
    cfg: &SshMcpConfig,
    remote_command: &str,
    timeout: Duration,
) -> Result<SshExecResult> {
    let args = cfg.build_ssh_args(remote_command);
    let mut cmd = Command::new(&cfg.ssh_bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Put ssh in its own process group so timeout termination cleanly kills any child processes
    // (such as ProxyCommand helpers) that inherit stdout/stderr pipes.
    // SAFETY: `setpgid(0, 0)` is async-signal-safe and affects only the spawned child.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn SSH binary '{}'", cfg.ssh_bin.display()))?;

    let child_pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_thread = thread::spawn(move || read_bounded_drain(stdout_pipe, MAX_STREAM_CAPTURE_BYTES));
    let stderr_thread = thread::spawn(move || read_bounded_drain(stderr_pipe, MAX_STREAM_CAPTURE_BYTES));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait().context("failed polling ssh process")? {
            break st;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            if child_pid > 0 && child_pid <= i32::MAX as u32 {
                let pgid = child_pid as libc::pid_t;
                // SAFETY: sending SIGKILL to the process group we created above before reaping.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            break child.wait().context("failed waiting for killed ssh process")?;
        }
        thread::sleep(Duration::from_millis(25));
    };

    let (stdout, stdout_truncated) = stdout_thread
        .join()
        .unwrap_or_else(|_| (String::new(), false));
    let (stderr, stderr_truncated) = stderr_thread
        .join()
        .unwrap_or_else(|_| (String::new(), false));

    Ok(SshExecResult {
        exit_code: status.code(),
        stdout,
        stderr,
        timed_out,
        stdout_truncated,
        stderr_truncated,
    })
}

fn read_bounded_drain<R: Read>(pipe: Option<R>, max_bytes: usize) -> (String, bool) {
    let Some(mut reader) = pipe else {
        return (String::new(), false);
    };
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if captured.len() < max_bytes {
                    let keep = (max_bytes - captured.len()).min(n);
                    captured.extend_from_slice(&chunk[..keep]);
                    if keep < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&captured).into_owned(), truncated)
}

/// Constant-time byte-slice comparison to prevent API key timing leaks.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let ab = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ab ^ bb;
    }
    diff == 0
}

/// Running handle for a background [`SshMcpConfig`] HTTP server (useful for embedding and tests).
pub struct SshMcpServerHandle {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl SshMcpServerHandle {
    /// Actual bound TCP address (useful when listening on port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Full Streamable HTTP MCP endpoint URL (`http://<local_addr>/mcp`).
    pub fn mcp_url(&self) -> String {
        format!("http://{}/mcp", self.local_addr)
    }

    /// Stops the server cleanly and waits for the accept loop to exit.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.local_addr, Duration::from_millis(250));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SshMcpServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Starts the SSH MCP server in a background thread and returns a handle to it.
pub fn spawn_ssh_mcp_server(cfg: SshMcpConfig) -> Result<SshMcpServerHandle> {
    cfg.validate()?;
    let listener = TcpListener::bind(&cfg.listen_addr).with_context(|| {
        format!(
            "failed to bind SSH MCP server on '{}'",
            cfg.listen_addr
        )
    })?;
    let local_addr = listener
        .local_addr()
        .context("failed to read local listener address")?;
    let cfg = Arc::new(cfg);
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);

    let accept_thread = thread::spawn(move || {
        for incoming in listener.incoming() {
            if shutdown_loop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = incoming else {
                if shutdown_loop.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            };
            if shutdown_loop.load(Ordering::SeqCst) {
                break;
            }
            let cfg_clone = Arc::clone(&cfg);
            thread::spawn(move || {
                let _ = handle_http_connection(stream, &cfg_clone);
            });
        }
    });

    Ok(SshMcpServerHandle {
        local_addr,
        shutdown,
        accept_thread: Some(accept_thread),
    })
}

/// Runs the SSH MCP server in the foreground until terminated.
pub fn run_ssh_mcp_server(cfg: SshMcpConfig) -> Result<()> {
    cfg.validate()?;
    let listener = TcpListener::bind(&cfg.listen_addr).with_context(|| {
        format!(
            "failed to bind SSH MCP server on '{}'",
            cfg.listen_addr
        )
    })?;
    let local_addr = listener
        .local_addr()
        .context("failed to read local listener address")?;
    eprintln!(
        "ai-mcp-ssh listening on http://{}/mcp (target: {}@{}:{}, key: {}, auth header: {})",
        local_addr,
        cfg.ssh_user,
        cfg.ssh_host,
        cfg.ssh_port,
        cfg.ssh_key_file.display(),
        cfg.auth_header
    );

    let cfg = Arc::new(cfg);
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let cfg_clone = Arc::clone(&cfg);
        thread::spawn(move || {
            let _ = handle_http_connection(stream, &cfg_clone);
        });
    }
    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn handle_http_connection(mut stream: TcpStream, cfg: &SshMcpConfig) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    let req = match read_http_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(HttpReadError::PayloadTooLarge) => {
            return write_http_json(
                &mut stream,
                413,
                "Payload Too Large",
                &[],
                &json!({ "error": "request body too large" }),
            );
        }
        Err(HttpReadError::BadRequest(msg)) => {
            return write_http_json(
                &mut stream,
                400,
                "Bad Request",
                &[],
                &json!({ "error": msg }),
            );
        }
        Err(HttpReadError::Io(e)) => return Err(e),
    };

    let route = req.path.split('?').next().unwrap_or(&req.path);

    if req.method == "GET" && route == "/health" {
        return write_http_json(&mut stream, 200, "OK", &[], &json!({ "ok": true }));
    }

    if route != "/mcp" {
        return write_http_json(
            &mut stream,
            404,
            "Not Found",
            &[],
            &json!({ "error": "not found" }),
        );
    }

    // Authenticate every `/mcp` request using constant-time comparison against the configured API key.
    let expected_header_key = cfg.auth_header.to_ascii_lowercase();
    let expected_value = cfg.expected_auth_value();
    let provided = req
        .headers
        .get(&expected_header_key)
        .map(String::as_str)
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), expected_value.as_bytes()) {
        return write_http_json(
            &mut stream,
            401,
            "Unauthorized",
            &[("WWW-Authenticate", "Bearer")],
            &json!({ "error": "unauthorized: invalid or missing API key" }),
        );
    }

    match req.method.as_str() {
        "POST" => handle_mcp_post(&mut stream, &req.body, cfg),
        "DELETE" => write_http_empty(&mut stream, 200, "OK", &[]),
        "GET" => write_http_json(
            &mut stream,
            405,
            "Method Not Allowed",
            &[("Allow", "POST, DELETE")],
            &json!({ "error": "SSE stream on GET /mcp is not supported; use POST /mcp" }),
        ),
        _ => write_http_json(
            &mut stream,
            405,
            "Method Not Allowed",
            &[("Allow", "POST, DELETE")],
            &json!({ "error": "method not allowed" }),
        ),
    }
}

fn handle_mcp_post(stream: &mut TcpStream, body: &[u8], cfg: &SshMcpConfig) -> io::Result<()> {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => {
            return write_http_json(
                stream,
                400,
                "Bad Request",
                &[],
                &jsonrpc_error(Value::Null, -32700, format!("parse error: {err}")),
            );
        }
    };

    if let Value::Array(items) = parsed {
        let mut responses = Vec::new();
        let mut session_id: Option<String> = None;
        for item in items {
            let (resp, sid) = dispatch_jsonrpc_message(item, cfg);
            if session_id.is_none() {
                session_id = sid;
            }
            if let Some(r) = resp {
                responses.push(r);
            }
        }
        if responses.is_empty() {
            return write_http_empty(stream, 202, "Accepted", &[]);
        }
        let extra: Vec<(&str, &str)> = session_id
            .as_deref()
            .map(|s| vec![("Mcp-Session-Id", s)])
            .unwrap_or_default();
        return write_http_json(stream, 200, "OK", &extra, &Value::Array(responses));
    }

    let (resp, session_id) = dispatch_jsonrpc_message(parsed, cfg);
    match resp {
        Some(payload) => {
            let extra: Vec<(&str, &str)> = session_id
                .as_deref()
                .map(|s| vec![("Mcp-Session-Id", s)])
                .unwrap_or_default();
            write_http_json(stream, 200, "OK", &extra, &payload)
        }
        None => write_http_empty(stream, 202, "Accepted", &[]),
    }
}

fn dispatch_jsonrpc_message(msg: Value, cfg: &SshMcpConfig) -> (Option<Value>, Option<String>) {
    let Some(obj) = msg.as_object() else {
        return (
            Some(jsonrpc_error(
                Value::Null,
                -32600,
                "invalid JSON-RPC request: expected object".to_string(),
            )),
            None,
        );
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // Response or malformed message without method: if no id, accept as notification.
        return match id {
            Some(req_id) => (
                Some(jsonrpc_error(
                    req_id,
                    -32600,
                    "invalid JSON-RPC request: missing 'method'".to_string(),
                )),
                None,
            ),
            None => (None, None),
        };
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no `id`) receive HTTP 202 Accepted with no body per MCP Streamable HTTP spec.
    let Some(req_id) = id else {
        return (None, None);
    };

    match method {
        "initialize" => {
            let client_version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            let session_id = new_session_id();
            let result = json!({
                "protocolVersion": client_version,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "ai-mcp-ssh",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            (Some(jsonrpc_result(req_id, result)), Some(session_id))
        }
        "ping" => (Some(jsonrpc_result(req_id, json!({}))), None),
        "tools/list" => {
            let desc = format!(
                "Execute a shell command on the remote host {}@{}:{} over SSH and return its exit code, stdout, and stderr.",
                cfg.ssh_user, cfg.ssh_host, cfg.ssh_port
            );
            let result = json!({
                "tools": [
                    {
                        "name": "ssh_exec",
                        "description": desc,
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "command": {
                                    "type": "string",
                                    "description": "Shell command to execute on the remote machine."
                                },
                                "timeout_secs": {
                                    "type": "integer",
                                    "description": format!(
                                        "Optional execution timeout in seconds (default: {}, max: {}).",
                                        cfg.default_timeout_secs, cfg.max_timeout_secs
                                    ),
                                    "minimum": 1,
                                    "maximum": cfg.max_timeout_secs
                                }
                            },
                            "required": ["command"],
                            "additionalProperties": false
                        }
                    }
                ]
            });
            (Some(jsonrpc_result(req_id, result)), None)
        }
        "tools/call" => (Some(handle_tools_call(req_id, &params, cfg)), None),
        "resources/list" => (Some(jsonrpc_result(req_id, json!({ "resources": [] }))), None),
        "prompts/list" => (Some(jsonrpc_result(req_id, json!({ "prompts": [] }))), None),
        other => (
            Some(jsonrpc_error(
                req_id,
                -32601,
                format!("method not found: {other}"),
            )),
            None,
        ),
    }
}

fn handle_tools_call(req_id: Value, params: &Value, cfg: &SshMcpConfig) -> Value {
    let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing required parameter 'name'".to_string());
    };
    if tool_name != "ssh_exec" {
        return jsonrpc_error(req_id, -32602, format!("unknown tool '{tool_name}'"));
    }

    let args = params.get("arguments").unwrap_or(&Value::Null);
    let Some(command) = args
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return jsonrpc_error(
            req_id,
            -32602,
            "tool 'ssh_exec' requires a non-empty string 'command' argument".to_string(),
        );
    };

    let timeout_secs = match args.get("timeout_secs") {
        None | Some(Value::Null) => cfg.default_timeout_secs,
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => n.min(cfg.max_timeout_secs),
            _ => {
                return jsonrpc_error(
                    req_id,
                    -32602,
                    "'timeout_secs' must be a positive integer".to_string(),
                );
            }
        },
    };

    match execute_ssh_command(cfg, command, Duration::from_secs(timeout_secs)) {
        Ok(res) => {
            let exit_desc = match res.exit_code {
                Some(code) => code.to_string(),
                None => "null".to_string(),
            };
            let mut text = format!("exit_code: {exit_desc}\n");
            if res.timed_out {
                text.push_str(&format!("timed_out: true (after {timeout_secs}s)\n"));
            }
            if !res.stdout.is_empty() {
                text.push_str("\nstdout:\n");
                text.push_str(&res.stdout);
                if !res.stdout.ends_with('\n') {
                    text.push('\n');
                }
                if res.stdout_truncated {
                    text.push_str("... (stdout truncated)\n");
                }
            }
            if !res.stderr.is_empty() {
                text.push_str("\nstderr:\n");
                text.push_str(&res.stderr);
                if !res.stderr.ends_with('\n') {
                    text.push('\n');
                }
                if res.stderr_truncated {
                    text.push_str("... (stderr truncated)\n");
                }
            }

            let is_error = res.timed_out;
            jsonrpc_result(
                req_id,
                json!({
                    "content": [
                        {
                            "type": "text",
                            "text": text
                        }
                    ],
                    "structuredContent": {
                        "exit_code": res.exit_code,
                        "stdout": res.stdout,
                        "stderr": res.stderr,
                        "timed_out": res.timed_out,
                        "stdout_truncated": res.stdout_truncated,
                        "stderr_truncated": res.stderr_truncated
                    },
                    "isError": is_error
                }),
            )
        }
        Err(err) => jsonrpc_result(
            req_id,
            json!({
                "content": [
                    {
                        "type": "text",
                        "text": format!("SSH execution error: {err:#}")
                    }
                ],
                "isError": true
            }),
        ),
    }
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn new_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("ssh-mcp-{}-{nanos:x}-{seq:x}", std::process::id())
}

enum HttpReadError {
    BadRequest(String),
    PayloadTooLarge,
    Io(io::Error),
}

impl From<io::Error> for HttpReadError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn read_http_request(stream: &mut TcpStream) -> std::result::Result<Option<HttpRequest>, HttpReadError> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    if request_line.len() > MAX_HTTP_HEADER_BYTES {
        return Err(HttpReadError::BadRequest("request line too long".to_string()));
    }
    let trimmed_req = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed_req.split_whitespace();
    let Some(method) = parts.next() else {
        return Err(HttpReadError::BadRequest("empty HTTP request line".to_string()));
    };
    let Some(path) = parts.next() else {
        return Err(HttpReadError::BadRequest("missing HTTP request path".to_string()));
    };
    let Some(version) = parts.next() else {
        return Err(HttpReadError::BadRequest("missing HTTP version".to_string()));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HttpReadError::BadRequest(format!(
            "unsupported HTTP version '{version}'"
        )));
    }

    let mut headers = BTreeMap::new();
    let mut header_bytes = request_line.len();
    loop {
        let mut line = String::new();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            return Err(HttpReadError::BadRequest(
                "unexpected EOF while reading HTTP headers".to_string(),
            ));
        }
        header_bytes += bytes_read;
        if header_bytes > MAX_HTTP_HEADER_BYTES {
            return Err(HttpReadError::BadRequest("HTTP headers too large".to_string()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(HttpReadError::BadRequest(format!(
                "malformed HTTP header line: {trimmed}"
            )));
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }

    if headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        reader.get_mut().flush()?;
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len_str) = headers.get("content-length") {
        let content_len: usize = len_str.parse().map_err(|_| {
            HttpReadError::BadRequest(format!("invalid Content-Length '{len_str}'"))
        })?;
        if content_len > MAX_HTTP_BODY_BYTES {
            return Err(HttpReadError::PayloadTooLarge);
        }
        let mut buf = vec![0u8; content_len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        headers,
        body,
    }))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> std::result::Result<Vec<u8>, HttpReadError> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            return Err(HttpReadError::BadRequest(
                "unexpected EOF in chunked body".to_string(),
            ));
        }
        let size_hex = size_line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_size = usize::from_str_radix(size_hex, 16).map_err(|_| {
            HttpReadError::BadRequest(format!("invalid chunk size '{size_hex}'"))
        })?;
        if chunk_size == 0 {
            // Drain trailer headers until empty line.
            loop {
                let mut trailer = String::new();
                let tn = reader.read_line(&mut trailer)?;
                if tn == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_size) > MAX_HTTP_BODY_BYTES {
            return Err(HttpReadError::PayloadTooLarge);
        }
        let start = out.len();
        out.resize(start + chunk_size, 0);
        reader.read_exact(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(HttpReadError::BadRequest(
                "missing CRLF after chunk payload".to_string(),
            ));
        }
    }
    Ok(out)
}

fn write_http_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    payload: &Value,
) -> io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn write_http_empty(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n"
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// Expands leading `~` in a CLI path using `$HOME` when available.
pub fn expand_cli_path(raw: &Path) -> PathBuf {
    let raw_str = raw.to_string_lossy();
    if raw_str == "~" || raw_str.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return crate::isolate::config::expand_tilde(&raw_str, Path::new(&home));
        }
    }
    raw.to_path_buf()
}
