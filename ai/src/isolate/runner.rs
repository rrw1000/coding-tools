use crate::isolate::config::{
    expand_env_template, expand_tilde, resolve_host_binary, BackendKind, CommandConfig, Config,
    ToolName, WorkdirAccess,
};
use crate::isolate::credentials::{
    SeedCopy, AGY_CREDENTIAL_ENV_VARS, AGY_HOME_SEED_PATHS, PI_CREDENTIAL_ENV_VARS,
    PI_HOME_SEED_PATHS,
};
use crate::isolate::image::ISOLATE_NET_INIT_PATH;
use crate::isolate::port_forward::{
    validate_and_dedup_ports, HostPortTunnelSpec, HOST_PORT_TUNNEL_SCRIPT_CONTAINER_PATH,
};
use crate::mcp::{McpServerPromptInfo, McpTunnelSpec, MCP_TUNNEL_SCRIPT_CONTAINER_PATH};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, IsTerminal};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Path inside the comms server container where the host log directory is mounted.
pub const COMMS_CONTAINER_PATH: &str = "/comms";

/// Directory inside containers where the shared comms Unix domain socket is mounted.
pub const COMMS_SOCKET_CONTAINER_DIR: &str = "/run/isolate-comms";

/// Full path to the comms Unix domain socket inside containers.
pub const COMMS_SOCKET_CONTAINER_PATH: &str = "/run/isolate-comms/comms.sock";

/// Host execution context captured once at startup (or mocked in tests).
#[derive(Debug, Clone)]
pub struct HostContext {
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub is_tty: bool,
    pub path_env: Option<OsString>,
    pub env_vars: BTreeMap<String, String>,
    /// Non-loopback host interface IPs that fall outside the statically blocked private/local
    /// CIDR ranges (e.g. a public IP assigned directly to a host NIC).
    pub host_non_private_ips: Vec<IpAddr>,
    /// Group ID of `/dev/kvm` on the host when `/dev/kvm` exists and is read/write accessible to
    /// the current user (used to enable hardware-accelerated Android emulation inside Docker).
    pub kvm_gid: Option<u32>,
}

impl HostContext {
    /// Captures the live host environment, UID/GID, home directory, and working directory.
    pub fn from_current_env() -> Result<Self> {
        // SAFETY: getuid/getgid are always safe to call and return the process's real IDs.
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let env_vars: BTreeMap<String, String> = std::env::vars().collect();
        let home = env_vars
            .get("HOME")
            .map(PathBuf::from)
            .context("HOME environment variable is not set")?;
        let cwd = std::env::current_dir().context("failed to determine current directory")?;
        let cwd = fs::canonicalize(&cwd).unwrap_or(cwd);
        let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let path_env = std::env::var_os("PATH");
        let host_non_private_ips = detect_host_non_private_ips();
        let kvm_gid = detect_host_kvm_gid();

        Ok(Self {
            uid,
            gid,
            home,
            cwd,
            is_tty,
            path_env,
            env_vars,
            host_non_private_ips,
            kvm_gid,
        })
    }

    /// Sets the exposed working directory to `dir` after verifying it exists and is a directory.
    pub fn with_workdir(mut self, dir: &Path) -> Result<Self> {
        self.cwd = resolve_workdir(dir)?;
        Ok(self)
    }
}

/// Returns `true` if `ip` is already covered by the static local/private/reserved IPv4
/// firewall rules in `isolate-net-init`.
pub fn is_statically_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0
        || o[0] == 10
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || o[0] == 127
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 224
}

/// Returns `true` if `ip` is already covered by the static local/private/reserved IPv6
/// firewall rules in `isolate-net-init`.
pub fn is_statically_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_statically_blocked_ipv4(v4);
    }
    let s = ip.segments();
    (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        || (s[0] & 0xff00) == 0xff00
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
}

/// Detects non-loopback host interface IP addresses that are not already covered by the static
/// local/private CIDR blocklist (for example, a public IP bound directly to a host NIC).
pub fn detect_host_non_private_ips() -> Vec<IpAddr> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` initializes `ifap` on success; we always free it with `freeifaddrs`.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return Vec::new();
    }

    let mut ips = BTreeSet::new();
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in the linked list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() && (ifa.ifa_flags & (libc::IFF_LOOPBACK as u32)) == 0 {
            // SAFETY: `ifa_addr` is non-null and holds a valid `sockaddr` header.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            match family {
                libc::AF_INET => {
                    // SAFETY: `sa_family == AF_INET` guarantees a `sockaddr_in` payload.
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !is_statically_blocked_ipv4(ip) {
                        ips.insert(IpAddr::V4(ip));
                    }
                }
                libc::AF_INET6 => {
                    // SAFETY: `sa_family == AF_INET6` guarantees a `sockaddr_in6` payload.
                    let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                    let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    if !is_statically_blocked_ipv6(ip) {
                        ips.insert(IpAddr::V6(ip));
                    }
                }
                _ => {}
            }
        }
        cur = ifa.ifa_next;
    }

    // SAFETY: `ifap` was returned by `getifaddrs` above.
    unsafe { libc::freeifaddrs(ifap) };

    ips.into_iter().collect()
}

/// Returns the GID of `/dev/kvm` when `/dev/kvm` exists and is read/write accessible to the
/// current host user, or `None` otherwise.
pub fn detect_host_kvm_gid() -> Option<u32> {
    // SAFETY: `access` with a NUL-terminated static path string is safe.
    let accessible = unsafe { libc::access(c"/dev/kvm".as_ptr(), libc::R_OK | libc::W_OK) } == 0;
    if !accessible {
        return None;
    }
    fs::metadata("/dev/kvm").ok().map(|m| m.gid())
}

/// Validates and canonicalizes the target working directory exposed inside the container.
pub fn resolve_workdir(dir: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(dir).with_context(|| {
        format!(
            "directory '{}' does not exist or is not accessible",
            dir.display()
        )
    })?;
    if !canonical.is_dir() {
        bail!("'{}' is not a directory", dir.display());
    }
    Ok(canonical)
}

/// Validates and resolves a shared inter-agent communication directory (`<commdir>`).
///
/// Returns `(resolved_path, needs_create)`. If `dir` exists, verifies it is a directory and
/// canonicalizes it (`needs_create = false`). If `dir` does not yet exist, resolves it to an
/// absolute path (canonicalizing its deepest existing ancestor when possible) and sets
/// `needs_create = true` so execution creates it without mutating disk during `--dry-run`.
pub fn resolve_commdir(dir: &Path) -> Result<(PathBuf, bool)> {
    if dir.as_os_str().is_empty() {
        bail!("commdir path cannot be empty");
    }
    if dir.exists() {
        let canonical = fs::canonicalize(dir).with_context(|| {
            format!(
                "commdir '{}' does not exist or is not accessible",
                dir.display()
            )
        })?;
        if !canonical.is_dir() {
            bail!("commdir '{}' is not a directory", dir.display());
        }
        return Ok((canonical, false));
    }

    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to determine current directory")?
            .join(dir)
    };

    // Canonicalize the deepest existing ancestor so symlinks (e.g. /var -> /private/var) are
    // normalized consistently while preserving non-existent trailing path components.
    let mut missing_tail = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            missing_tail.push(name.to_os_string());
        } else {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }

    let mut resolved = if cur.exists() {
        if !cur.is_dir() {
            bail!(
                "commdir '{}' cannot be created because '{}' is not a directory",
                dir.display(),
                cur.display()
            );
        }
        fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf())
    } else {
        abs
    };
    for part in missing_tail.into_iter().rev() {
        resolved.push(part);
    }

    Ok((resolved, true))
}

/// Resolved bind mount ready for container runtime argument generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMount {
    pub source: PathBuf,
    pub target: PathBuf,
    pub readonly: bool,
}

/// Host path mounted read-only into the container and copied to `target` at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCopy {
    pub source: PathBuf,
    pub staging: PathBuf,
    pub target: PathBuf,
    pub is_dir: bool,
    pub restrict_mode: bool,
}

#[derive(Debug, Clone)]
struct ActiveProcess {
    pid: u32,
    docker_container_name: Option<String>,
}

/// Cooperative + OS-level cancellation handle for stopping a running agent container cleanly.
#[derive(Debug, Default)]
pub struct CancelToken {
    cancelled: AtomicBool,
    active_process: Mutex<Option<ActiveProcess>>,
    condvar: Condvar,
}

impl CancelToken {
    /// Creates a new uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Blocks until this token is cancelled or `timeout` elapses; returns `true` if cancelled.
    pub fn wait_cancelled_timeout(&self, timeout: Duration) -> bool {
        let guard = self
            .active_process
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        let (_guard, _) = self
            .condvar
            .wait_timeout_while(guard, timeout, |_| !self.cancelled.load(Ordering::SeqCst))
            .unwrap_or_else(|p| p.into_inner());
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Requests cancellation and terminates any currently running child process / Docker container.
    pub fn cancel(&self) {
        let active = {
            let guard = self
                .active_process
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.cancelled.store(true, Ordering::SeqCst);
            self.condvar.notify_all();
            guard.clone()
        };
        if let Some(proc) = active {
            terminate_active_process(&proc);
        }
    }

    fn register_process(&self, pid: u32, docker_container_name: Option<String>) -> bool {
        let mut guard = self
            .active_process
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        *guard = Some(ActiveProcess {
            pid,
            docker_container_name,
        });
        true
    }

    fn clear_process(&self) {
        let mut guard = self
            .active_process
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *guard = None;
    }
}

fn terminate_active_process(proc: &ActiveProcess) {
    if let Some(name) = &proc.docker_container_name {
        let _ = Command::new("docker")
            .args(["stop", "-t", "2", name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if proc.pid > 0 && proc.pid <= i32::MAX as u32 {
        let pid = proc.pid as libc::pid_t;
        // SAFETY: sending SIGKILL to the dedicated process group (created via setpgid) and PID
        // of a child we spawned and have not yet reaped.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

/// Complete container invocation plan before execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub create_dirs: Vec<PathBuf>,
}

/// Result of running a container invocation as a child process with captured stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
}

impl Invocation {
    /// Formats the invocation as a shell-escaped command string for `--dry-run`.
    pub fn format_shell_command(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .map(shell_escape)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Creates any missing host directories queued via `create_if_missing`.
    pub fn ensure_create_dirs(&self) -> Result<()> {
        for dir in &self.create_dirs {
            fs::create_dir_all(dir).with_context(|| {
                format!("failed to create missing mount directory '{}'", dir.display())
            })?;
        }
        Ok(())
    }

    /// Runs the container invocation as a child process with stdin closed, stderr inherited
    /// (for live progress/diagnostics), and stdout captured.
    pub fn run_capturing_stdout(&self) -> Result<RunOutput> {
        self.run_capturing_stdout_with_line_cb(|_| {})
    }

    /// Runs the container invocation as a child process with stdin closed, stderr inherited
    /// (for live progress/diagnostics), and stdout captured while streaming each completed line
    /// to `on_line`.
    pub fn run_capturing_stdout_with_line_cb<F>(&self, on_line: F) -> Result<RunOutput>
    where
        F: FnMut(&str),
    {
        self.run_capturing_stdout_cancellable_with_line_cb(None, on_line)
    }

    /// Runs the container invocation like [`Invocation::run_capturing_stdout_with_line_cb`],
    /// supporting live cancellation via `cancel`.
    pub fn run_capturing_stdout_cancellable_with_line_cb<F>(
        &self,
        cancel: Option<&CancelToken>,
        on_line: F,
    ) -> Result<RunOutput>
    where
        F: FnMut(&str),
    {
        self.run_capturing_output_inner(cancel, on_line, None::<fn(&str)>)
    }

    /// Runs the container invocation as a child process with stdin closed, capturing `stdout`
    /// while streaming completed `stdout` lines to `on_stdout_line` and completed `stderr` lines
    /// to `on_stderr_line` in real time.
    pub fn run_capturing_output_with_cbs<FOut, FErr>(
        &self,
        on_stdout_line: FOut,
        on_stderr_line: FErr,
    ) -> Result<RunOutput>
    where
        FOut: FnMut(&str),
        FErr: FnMut(&str) + Send,
    {
        self.run_capturing_output_cancellable_with_cbs(None, on_stdout_line, on_stderr_line)
    }

    /// Like [`Invocation::run_capturing_output_with_cbs`], supporting live cancellation via `cancel`.
    pub fn run_capturing_output_cancellable_with_cbs<FOut, FErr>(
        &self,
        cancel: Option<&CancelToken>,
        on_stdout_line: FOut,
        on_stderr_line: FErr,
    ) -> Result<RunOutput>
    where
        FOut: FnMut(&str),
        FErr: FnMut(&str) + Send,
    {
        self.run_capturing_output_inner(cancel, on_stdout_line, Some(on_stderr_line))
    }

    fn run_capturing_output_inner<FOut, FErr>(
        &self,
        cancel: Option<&CancelToken>,
        mut on_stdout_line: FOut,
        on_stderr_line: Option<FErr>,
    ) -> Result<RunOutput>
    where
        FOut: FnMut(&str),
        FErr: FnMut(&str) + Send,
    {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Ok(RunOutput {
                exit_code: None,
                success: false,
                stdout: String::new(),
            });
        }

        self.ensure_create_dirs()?;

        let pipe_stderr = on_stderr_line.is_some();
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(if pipe_stderr {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        if cancel.is_some() {
            // Put cancellable children in their own process group so stopping kills any
            // subprocesses holding stdout/stderr open immediately.
            // SAFETY: `setpgid(0, 0)` is async-signal-safe and only affects the spawned child.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to execute container runtime '{}'",
                self.program
            )
        })?;

        let docker_name = if self.program == "docker" {
            self.args
                .windows(2)
                .find(|w| w[0] == "--name")
                .map(|w| w[1].clone())
        } else {
            None
        };

        if let Some(tok) = cancel {
            if !tok.register_process(child.id(), docker_name.clone()) {
                terminate_active_process(&ActiveProcess {
                    pid: child.id(),
                    docker_container_name: docker_name,
                });
                let _ = child.wait();
                return Ok(RunOutput {
                    exit_code: None,
                    success: false,
                    stdout: String::new(),
                });
            }
        }

        let mut stdout_buf = String::new();
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();
        let program_name = self.program.as_str();

        let read_result: Result<()> = std::thread::scope(|scope| {
            let stderr_handle = match (child_stderr, on_stderr_line) {
                (Some(stderr_pipe), Some(mut err_cb)) => Some(scope.spawn(move || {
                    let mut reader = BufReader::new(stderr_pipe);
                    let mut line_bytes = Vec::new();
                    loop {
                        line_bytes.clear();
                        match reader.read_until(b'\n', &mut line_bytes) {
                            Ok(0) => break,
                            Ok(_) => {
                                let line = String::from_utf8_lossy(&line_bytes);
                                let trimmed = line.trim_end_matches(['\r', '\n']);
                                err_cb(trimmed);
                            }
                            Err(_) => break,
                        }
                    }
                })),
                _ => None,
            };

            let stdout_res: Result<()> = (|| {
                if let Some(stdout_pipe) = child_stdout {
                    let mut reader = BufReader::new(stdout_pipe);
                    let mut line_bytes = Vec::new();
                    loop {
                        line_bytes.clear();
                        match reader.read_until(b'\n', &mut line_bytes) {
                            Ok(0) => break,
                            Ok(_) => {
                                let line = String::from_utf8_lossy(&line_bytes);
                                stdout_buf.push_str(&line);
                                let trimmed_line = line.trim_end_matches(['\r', '\n']);
                                on_stdout_line(trimmed_line);
                            }
                            Err(_) if cancel.is_some_and(|c| c.is_cancelled()) => break,
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!(
                                        "failed reading stdout from container runtime '{}'",
                                        program_name
                                    )
                                });
                            }
                        }
                    }
                }
                Ok(())
            })();

            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }

            stdout_res
        });

        let status = child.wait().with_context(|| {
            format!(
                "failed while waiting for container runtime '{}'",
                self.program
            )
        });

        if let Some(tok) = cancel {
            tok.clear_process();
        }

        read_result?;
        let status = status?;

        Ok(RunOutput {
            exit_code: status.code(),
            success: status.success(),
            stdout: stdout_buf,
        })
    }

    /// Creates any missing directories queued via `create_if_missing` and replaces the
    /// current process with the configured container command.
    pub fn exec(self) -> Result<()> {
        self.ensure_create_dirs()?;

        let err = Command::new(&self.program).args(&self.args).exec();
        Err(anyhow::Error::new(err)).with_context(|| {
            format!(
                "failed to execute container runtime '{}'",
                self.program
            )
        })
    }

    /// Runs the container interactively as a child process with inherited stdio and returns its
    /// exit code. Used when host-side RAII cleanup (such as temporary staged credentials) must
    /// run after the container exits.
    pub fn run_interactive(&self) -> Result<i32> {
        self.ensure_create_dirs()?;

        let status = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .with_context(|| {
                format!(
                    "failed to execute container runtime '{}'",
                    self.program
                )
            })?;

        Ok(status.code().unwrap_or(1))
    }
}

/// Additional host-to-container bind mount (e.g. a shared `.git` common directory for worktrees).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraMount {
    pub source: PathBuf,
    pub target: PathBuf,
    pub readonly: bool,
}

/// Per-invocation CLI overrides applied on top of YAML configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InvocationOverrides {
    pub backend: Option<BackendKind>,
    pub docker_image: Option<String>,
    /// Optional explicit Docker container name (`--name`), enabling targeted `docker stop`
    /// when a managed swarm worker is cancelled.
    pub docker_container_name: Option<String>,
    pub workdir_access: Option<WorkdirAccess>,
    /// Host socket directory mounted at `/run/isolate-comms` so agents talk to the comms server
    /// over `/run/isolate-comms/comms.sock` instead of accessing `<commdir>` directly.
    pub comms_socket_dir: Option<PathBuf>,
    pub extra_mounts: Vec<ExtraMount>,
    pub extra_copies: Vec<SeedCopy>,
    pub extra_env: BTreeMap<String, String>,
    /// Optional container-side loopback TCP-to-Unix-socket tunnels started before exec'ing the
    /// container command so isolated containers can reach host-local or private MCP servers.
    pub mcp_tunnels: Vec<McpTunnelSpec>,
    /// Optional container-side loopback TCP-to-Unix-socket tunnels started before exec'ing the
    /// container command so isolated containers can reach forwarded host ports (e.g. port 9931
    /// for a host `llama-cpp` server) via `127.0.0.1:<port>` / `localhost:<port>`.
    pub host_port_tunnels: Vec<HostPortTunnelSpec>,
    /// Non-secret metadata for configured MCP servers surfaced in agent prompts.
    pub mcp_servers: Vec<McpServerPromptInfo>,
}

/// Resolved Docker target settings for pre-flight image validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerTarget {
    pub image: String,
    pub block_local_network: bool,
    pub require_pi: bool,
}

fn lookup_command<'a>(config: &'a Config, cmd_name: &str) -> Result<&'a CommandConfig> {
    config.commands.get(cmd_name).with_context(|| {
        let configured: Vec<&str> = config.commands.keys().map(String::as_str).collect();
        let cfg_source = config.source_display();
        if configured.is_empty() {
            format!(
                "command '{}' is not configured (no commands defined in '{}')",
                cmd_name, cfg_source
            )
        } else {
            format!(
                "command '{}' is not configured in '{}' (available: {})",
                cmd_name,
                cfg_source,
                configured.join(", ")
            )
        }
    })
}

/// Returns the effective Docker image and network-isolation setting for `cmd_name`,
/// or `None` if the command uses a non-Docker backend.
pub fn resolve_docker_target(
    config: &Config,
    cmd_name: &str,
    overrides: &InvocationOverrides,
) -> Result<Option<DockerTarget>> {
    let cmd_cfg = lookup_command(config, cmd_name)?;

    let backend = overrides
        .backend
        .or(cmd_cfg.backend)
        .unwrap_or(config.backend);
    if backend != BackendKind::Docker {
        return Ok(None);
    }

    let mut docker_cfg = config.docker.with_overrides(cmd_cfg.docker.as_ref());
    if let Some(image) = &overrides.docker_image {
        docker_cfg.image = image.clone();
    }
    let block_local_network =
        docker_cfg.block_local_network && docker_cfg.network.as_deref() != Some("none");
    let tool = ToolName::from_command(cmd_name);
    let mount_host_bin = cmd_cfg
        .mount_host_bin
        .unwrap_or_else(|| tool.default_mount_host_bin());
    Ok(Some(DockerTarget {
        image: docker_cfg.image,
        block_local_network,
        require_pi: tool == ToolName::Pi && !mount_host_bin,
    }))
}

/// Returns the effective Docker image for `cmd_name`, or `None` if the command uses a non-Docker backend.
pub fn resolve_docker_image(
    config: &Config,
    cmd_name: &str,
    overrides: &InvocationOverrides,
) -> Result<Option<String>> {
    Ok(resolve_docker_target(config, cmd_name, overrides)?.map(|t| t.image))
}

/// Returns the deduplicated list of host TCP ports to forward into containers for `cmd_name`,
/// or an empty list when using a non-Docker backend or when Docker uses `network: host` / `none`.
pub fn resolve_forward_host_ports(
    config: &Config,
    cmd_name: &str,
    overrides: &InvocationOverrides,
) -> Result<Vec<u16>> {
    let cmd_cfg = lookup_command(config, cmd_name)?;
    let backend = overrides
        .backend
        .or(cmd_cfg.backend)
        .unwrap_or(config.backend);
    if backend != BackendKind::Docker {
        return Ok(Vec::new());
    }

    let docker_cfg = config.docker.with_overrides(cmd_cfg.docker.as_ref());
    if matches!(docker_cfg.network.as_deref(), Some("host") | Some("none")) {
        return Ok(Vec::new());
    }

    validate_and_dedup_ports(&docker_cfg.forward_host_ports)
}

/// Builds the container `Invocation` for `cmd_name` with `user_args`.
pub fn build_invocation(
    config: &Config,
    cmd_name: &str,
    user_args: &[String],
    overrides: &InvocationOverrides,
    ctx: &HostContext,
) -> Result<Invocation> {
    let cmd_cfg = lookup_command(config, cmd_name)?;

    let tool = ToolName::from_command(cmd_name);
    let writable_home = cmd_cfg
        .writable_home
        .unwrap_or_else(|| tool.default_writable_home());
    let workdir_access = overrides.workdir_access.unwrap_or(cmd_cfg.workdir_access);
    let canonical_home = fs::canonicalize(&ctx.home).unwrap_or_else(|_| ctx.home.clone());
    if writable_home
        && workdir_access != WorkdirAccess::None
        && (ctx.cwd == ctx.home || ctx.cwd == canonical_home)
    {
        bail!(
            "cannot use HOME ('{}') directly as the target directory for '{}': writable isolated home prevents direct host HOME access",
            ctx.home.display(),
            cmd_name
        );
    }

    let backend = overrides
        .backend
        .or(cmd_cfg.backend)
        .unwrap_or(config.backend);
    let mount_host_bin = cmd_cfg
        .mount_host_bin
        .unwrap_or_else(|| tool.default_mount_host_bin());
    let cfg_source = config.source_display();
    let host_bin = match backend {
        BackendKind::Docker if !mount_host_bin => None,
        _ => Some(
            resolve_host_binary(&cmd_cfg.bin, &ctx.home, ctx.path_env.as_deref()).with_context(
                || {
                    format!(
                        "invalid binary configured for command '{}' in '{}'",
                        cmd_name, cfg_source
                    )
                },
            )?,
        ),
    };
    let container_bin = match backend {
        BackendKind::Bwrap if !mount_host_bin => format!("/run/isolate-bin/{}", cmd_name),
        BackendKind::Docker => cmd_cfg
            .container_bin
            .clone()
            .unwrap_or_else(|| format!("/usr/local/bin/{}", cmd_name)),
        BackendKind::Bwrap => cmd_cfg
            .container_bin
            .clone()
            .unwrap_or_else(|| format!("/run/isolate-bin/{}", cmd_name)),
    };

    let mut env_map = resolve_env(tool, cmd_cfg, ctx);
    for (k, v) in &overrides.extra_env {
        env_map.insert(k.clone(), v.clone());
    }
    let (mounts, copies, create_dirs) = resolve_mounts(
        tool,
        cmd_name,
        &cfg_source,
        cmd_cfg,
        ctx,
        &canonical_home,
        &env_map,
        overrides.comms_socket_dir.as_deref(),
        &overrides.extra_mounts,
        &overrides.extra_copies,
    )?;

    let mut command_args = cmd_cfg.args.clone();
    command_args.extend(user_args.iter().cloned());

    for host_tun in &overrides.host_port_tunnels {
        if overrides
            .mcp_tunnels
            .iter()
            .any(|m| m.local_port == host_tun.local_port)
        {
            bail!(
                "container loopback port {} is configured for both host port forwarding and an MCP tunnel",
                host_tun.local_port
            );
        }
    }

    match backend {
        BackendKind::Docker => build_docker_invocation(
            config,
            cmd_cfg,
            overrides.docker_image.as_deref(),
            overrides.docker_container_name.as_deref(),
            workdir_access,
            writable_home,
            host_bin.as_deref(),
            &container_bin,
            &mounts,
            &copies,
            &overrides.mcp_tunnels,
            &overrides.host_port_tunnels,
            create_dirs,
            &env_map,
            &command_args,
            ctx,
        ),
        BackendKind::Bwrap => build_bwrap_invocation(
            config,
            cmd_cfg,
            tool,
            workdir_access,
            host_bin
                .as_deref()
                .expect("bwrap always resolves host binary"),
            &container_bin,
            &mounts,
            &copies,
            &overrides.mcp_tunnels,
            &overrides.host_port_tunnels,
            create_dirs,
            &env_map,
            &command_args,
            ctx,
        ),
    }
}

fn path_is_within(path: &Path, base: &Path, canonical_base: &Path) -> bool {
    if path.starts_with(base) || path.starts_with(canonical_base) {
        return true;
    }
    if let Ok(canon) = fs::canonicalize(path) {
        return canon.starts_with(base) || canon.starts_with(canonical_base);
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn resolve_mounts(
    tool: ToolName,
    cmd_name: &str,
    cfg_source: &str,
    cmd_cfg: &CommandConfig,
    ctx: &HostContext,
    canonical_home: &Path,
    env_map: &BTreeMap<String, String>,
    comms_socket_dir: Option<&Path>,
    extra_mounts: &[ExtraMount],
    extra_copies: &[SeedCopy],
) -> Result<(Vec<ResolvedMount>, Vec<ResolvedCopy>, Vec<PathBuf>)> {
    let mut resolved = Vec::with_capacity(cmd_cfg.mounts.len());
    let mut copies = Vec::new();
    let mut create_dirs = Vec::new();

    for m in &cmd_cfg.mounts {
        let expanded_src = expand_env_template(&m.source, |k| ctx.env_vars.get(k).cloned())
            .unwrap_or_else(|| m.source.clone());
        let src_path = expand_tilde(&expanded_src, &ctx.home);

        let target_raw = m.target.as_deref().unwrap_or(&m.source);
        let expanded_tgt = expand_env_template(target_raw, |k| ctx.env_vars.get(k).cloned())
            .unwrap_or_else(|| target_raw.to_string());
        let tgt_path = expand_tilde(&expanded_tgt, &ctx.home);

        // For agent commands (`agy`, `pi`), never bind-mount host $HOME paths read-write directly; copy them at startup.
        let force_copy =
            tool.is_agent() && !m.readonly && path_is_within(&src_path, &ctx.home, canonical_home);
        if m.copy || force_copy {
            if src_path.exists() {
                let final_src = fs::canonicalize(&src_path).unwrap_or(src_path);
                let is_dir = final_src.is_dir();
                let staging = PathBuf::from(format!("/run/isolate-seed/{}", copies.len()));
                copies.push(ResolvedCopy {
                    source: final_src,
                    staging,
                    target: tgt_path,
                    is_dir,
                    restrict_mode: false,
                });
            } else if m.optional || m.create_if_missing {
                continue;
            } else {
                bail!(
                    "configured mount source '{}' for command '{}' in '{}' does not exist",
                    src_path.display(),
                    cmd_name,
                    cfg_source
                );
            }
            continue;
        }

        let final_src = if src_path.exists() {
            fs::canonicalize(&src_path).unwrap_or(src_path)
        } else if m.create_if_missing {
            create_dirs.push(src_path.clone());
            src_path
        } else if m.optional {
            continue;
        } else {
            bail!(
                "configured mount source '{}' for command '{}' in '{}' does not exist",
                src_path.display(),
                cmd_name,
                cfg_source
            );
        };

        resolved.push(ResolvedMount {
            source: final_src,
            target: tgt_path,
            readonly: m.readonly,
        });
    }

    if tool.is_agent() {
        let seed_paths: &[&str] = match tool {
            ToolName::Agy => AGY_HOME_SEED_PATHS,
            ToolName::Pi => PI_HOME_SEED_PATHS,
            ToolName::Other => &[],
        };
        for rel in seed_paths {
            let candidate = ctx.home.join(rel);
            let already_configured = copies.iter().any(|c| c.target == candidate)
                || resolved.iter().any(|m| m.target == candidate);
            if !already_configured && candidate.exists() {
                let final_src =
                    fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                let is_dir = final_src.is_dir();
                let staging = PathBuf::from(format!("/run/isolate-seed/{}", copies.len()));
                copies.push(ResolvedCopy {
                    source: final_src,
                    staging,
                    target: candidate,
                    is_dir,
                    restrict_mode: !is_dir && rel.ends_with(".json"),
                });
            }
        }

        // For `pi`, if `PI_CODING_AGENT_DIR` points to an existing host directory, stage it into
        // the container (copied into tmpfs `$HOME` if under `$HOME`, or mounted read-only otherwise).
        if tool == ToolName::Pi {
            if let Some(pi_dir_raw) = env_map.get("PI_CODING_AGENT_DIR") {
                let trimmed = pi_dir_raw.trim();
                if !trimmed.is_empty() {
                    let pi_dir = expand_tilde(trimmed, &ctx.home);
                    if pi_dir.is_dir() {
                        let already_configured = copies.iter().any(|c| c.target == pi_dir)
                            || resolved.iter().any(|m| m.target == pi_dir);
                        if !already_configured {
                            let final_src =
                                fs::canonicalize(&pi_dir).unwrap_or_else(|_| pi_dir.clone());
                            if path_is_within(&pi_dir, &ctx.home, canonical_home) {
                                let staging =
                                    PathBuf::from(format!("/run/isolate-seed/{}", copies.len()));
                                copies.push(ResolvedCopy {
                                    source: final_src,
                                    staging,
                                    target: pi_dir,
                                    is_dir: true,
                                    restrict_mode: false,
                                });
                            } else {
                                resolved.push(ResolvedMount {
                                    source: final_src,
                                    target: pi_dir,
                                    readonly: true,
                                });
                            }
                        }
                    }
                }
            }
        }

        // If `GOOGLE_APPLICATION_CREDENTIALS` points to an existing host file, make it readable
        // inside the container at the same path.
        if let Some(adc_raw) = env_map.get("GOOGLE_APPLICATION_CREDENTIALS") {
            let adc_path = expand_tilde(adc_raw, &ctx.home);
            if adc_path.is_file() {
                let already_configured = copies.iter().any(|c| c.target == adc_path)
                    || resolved.iter().any(|m| m.target == adc_path);
                if !already_configured {
                    let final_src =
                        fs::canonicalize(&adc_path).unwrap_or_else(|_| adc_path.clone());
                    if path_is_within(&adc_path, &ctx.home, canonical_home) {
                        let staging = PathBuf::from(format!("/run/isolate-seed/{}", copies.len()));
                        copies.push(ResolvedCopy {
                            source: final_src,
                            staging,
                            target: adc_path,
                            is_dir: false,
                            restrict_mode: true,
                        });
                    } else {
                        resolved.push(ResolvedMount {
                            source: final_src,
                            target: adc_path,
                            readonly: true,
                        });
                    }
                }
            }
        }
    }

    // Mount the communication server's Unix socket directory at `/run/isolate-comms` so agents
    // communicate solely via the comms server (never directly reading/writing `<commdir>`).
    if let Some(sock_dir) = comms_socket_dir {
        let resolved_sock = if sock_dir.exists() {
            let canonical = fs::canonicalize(sock_dir).with_context(|| {
                format!(
                    "comms socket directory '{}' is not accessible",
                    sock_dir.display()
                )
            })?;
            if !canonical.is_dir() {
                bail!(
                    "comms socket path '{}' is not a directory",
                    sock_dir.display()
                );
            }
            canonical
        } else {
            sock_dir.to_path_buf()
        };
        resolved.push(ResolvedMount {
            source: resolved_sock,
            target: PathBuf::from(COMMS_SOCKET_CONTAINER_DIR),
            readonly: false,
        });
    }

    // Append explicit extra bind mounts (e.g. shared `.git` common directory for swarm worktrees).
    for extra in extra_mounts {
        let final_src = if extra.source.exists() {
            fs::canonicalize(&extra.source).unwrap_or_else(|_| extra.source.clone())
        } else {
            extra.source.clone()
        };
        resolved.push(ResolvedMount {
            source: final_src,
            target: extra.target.clone(),
            readonly: extra.readonly,
        });
    }

    // Append host-staged extra copies (e.g. keyring-extracted OAuth tokens) last so they are
    // written after directory copies and never overwritten.
    for extra in extra_copies {
        if !extra.source.exists() {
            continue;
        }
        let final_src = fs::canonicalize(&extra.source).unwrap_or_else(|_| extra.source.clone());
        let is_dir = final_src.is_dir();
        let staging = PathBuf::from(format!("/run/isolate-seed/{}", copies.len()));
        copies.push(ResolvedCopy {
            source: final_src,
            staging,
            target: extra.target.clone(),
            is_dir,
            restrict_mode: extra.restrict_mode,
        });
    }

    Ok((resolved, copies, create_dirs))
}

fn build_startup_script(
    copies: &[ResolvedCopy],
    mcp_tunnels: &[McpTunnelSpec],
    host_port_tunnels: &[HostPortTunnelSpec],
) -> String {
    let mut steps = vec!["set -e".to_string()];
    for c in copies {
        let staging_str = c.staging.to_string_lossy();
        let target_str = c.target.to_string_lossy();
        let target_esc = shell_escape(&target_str);
        if c.is_dir {
            let src_dot = format!("{}/.", staging_str);
            let src_esc = shell_escape(&src_dot);
            steps.push(format!(
                "mkdir -p {target_esc} && (cp -RL {src_esc} {target_esc} 2>/dev/null || true) && chmod -R u+w {target_esc}"
            ));
        } else {
            let src_esc = shell_escape(&staging_str);
            let mode = if c.restrict_mode { "0600" } else { "u+w" };
            if let Some(parent) = c.target.parent().filter(|p| !p.as_os_str().is_empty()) {
                let parent_esc = shell_escape(&parent.to_string_lossy());
                steps.push(format!(
                    "mkdir -p {parent_esc} && cp -L {src_esc} {target_esc} && chmod {mode} {target_esc}"
                ));
            } else {
                steps.push(format!(
                    "cp -L {src_esc} {target_esc} && chmod {mode} {target_esc}"
                ));
            }
        }
    }
    if !mcp_tunnels.is_empty() {
        let script_esc = shell_escape(MCP_TUNNEL_SCRIPT_CONTAINER_PATH);
        let ready_esc = shell_escape("/tmp/.isolate-mcp-ready");
        let err_esc = shell_escape("/tmp/.isolate-mcp-tunnel.err");
        let spec_args: Vec<String> = mcp_tunnels
            .iter()
            .map(|t| shell_escape(&format!("{}:{}", t.local_port, t.socket_path.display())))
            .collect();
        steps.push(format!(
            "rm -f {ready_esc} {err_esc}; \
             node {script_esc} {ready_esc} {} </dev/null >/dev/null 2>{err_esc} & \
             _mcp_pid=$!; _mcp_i=0; \
             while [ ! -f {ready_esc} ]; do \
               if ! kill -0 \"$_mcp_pid\" 2>/dev/null; then \
                 cat {err_esc} >&2 || true; \
                 echo 'isolate-mcp-tunnel: failed to start' >&2; \
                 exit 1; \
               fi; \
               _mcp_i=$((_mcp_i + 1)); \
               if [ \"$_mcp_i\" -ge 200 ]; then \
                 echo 'isolate-mcp-tunnel: timed out waiting for tunnel' >&2; \
                 exit 1; \
               fi; \
               sleep 0.05; \
             done",
            spec_args.join(" ")
        ));
    }
    if !host_port_tunnels.is_empty() {
        let script_esc = shell_escape(HOST_PORT_TUNNEL_SCRIPT_CONTAINER_PATH);
        let ready_esc = shell_escape("/tmp/.isolate-ports-ready");
        let err_esc = shell_escape("/tmp/.isolate-ports-tunnel.err");
        let spec_args: Vec<String> = host_port_tunnels
            .iter()
            .map(|t| shell_escape(&format!("{}:{}", t.local_port, t.socket_path.display())))
            .collect();
        steps.push(format!(
            "rm -f {ready_esc} {err_esc}; \
             if ! command -v node >/dev/null 2>&1; then \
               echo 'isolate-port-tunnel: node is not installed in container image (install node or set docker.forward_host_ports: [])' >&2; \
               exit 1; \
             fi; \
             node {script_esc} {ready_esc} {} </dev/null >/dev/null 2>{err_esc} & \
             _port_pid=$!; _port_i=0; \
             while [ ! -f {ready_esc} ]; do \
               if ! kill -0 \"$_port_pid\" 2>/dev/null; then \
                 cat {err_esc} >&2 || true; \
                 echo 'isolate-port-tunnel: failed to start' >&2; \
                 exit 1; \
               fi; \
               _port_i=$((_port_i + 1)); \
               if [ \"$_port_i\" -ge 200 ]; then \
                 echo 'isolate-port-tunnel: timed out waiting for tunnel' >&2; \
                 exit 1; \
               fi; \
               sleep 0.05; \
             done",
            spec_args.join(" ")
        ));
    }
    steps.push("exec \"$@\"".to_string());
    steps.join("; ")
}

fn push_container_command(
    args: &mut Vec<String>,
    container_bin: &str,
    copies: &[ResolvedCopy],
    mcp_tunnels: &[McpTunnelSpec],
    host_port_tunnels: &[HostPortTunnelSpec],
    command_args: &[String],
) {
    if copies.is_empty() && mcp_tunnels.is_empty() && host_port_tunnels.is_empty() {
        args.push(container_bin.to_string());
        args.extend(command_args.iter().cloned());
    } else {
        args.push("/bin/sh".to_string());
        args.push("-c".to_string());
        args.push(build_startup_script(copies, mcp_tunnels, host_port_tunnels));
        args.push("isolate-init".to_string());
        args.push(container_bin.to_string());
        args.extend(command_args.iter().cloned());
    }
}

fn resolve_env(
    tool: ToolName,
    cmd_cfg: &CommandConfig,
    ctx: &HostContext,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in &cmd_cfg.passthrough_env {
        if let Some(val) = ctx.env_vars.get(key) {
            out.insert(key.clone(), val.clone());
        }
    }
    let credential_env_vars: &[&str] = match tool {
        ToolName::Agy => AGY_CREDENTIAL_ENV_VARS,
        ToolName::Pi => PI_CREDENTIAL_ENV_VARS,
        ToolName::Other => &[],
    };
    for key in credential_env_vars {
        if !out.contains_key(*key) {
            if let Some(val) = ctx.env_vars.get(*key) {
                if !val.is_empty() {
                    out.insert((*key).to_string(), val.clone());
                }
            }
        }
    }
    for (key, template) in &cmd_cfg.env {
        if let Some(val) = expand_env_template(template, |k| ctx.env_vars.get(k).cloned()) {
            out.insert(key.clone(), val);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_docker_invocation(
    config: &Config,
    cmd_cfg: &CommandConfig,
    docker_image_override: Option<&str>,
    docker_container_name: Option<&str>,
    workdir_access: WorkdirAccess,
    writable_home: bool,
    host_bin: Option<&Path>,
    container_bin: &str,
    mounts: &[ResolvedMount],
    copies: &[ResolvedCopy],
    mcp_tunnels: &[McpTunnelSpec],
    host_port_tunnels: &[HostPortTunnelSpec],
    create_dirs: Vec<PathBuf>,
    env_map: &BTreeMap<String, String>,
    command_args: &[String],
    ctx: &HostContext,
) -> Result<Invocation> {
    let mut docker_cfg = config.docker.with_overrides(cmd_cfg.docker.as_ref());
    if let Some(image) = docker_image_override {
        docker_cfg.image = image.to_string();
    }

    if docker_cfg.block_local_network && docker_cfg.network.as_deref() == Some("host") {
        bail!(
            "invalid Docker configuration in '{}': docker.network 'host' cannot be combined with block_local_network: true (set block_local_network: false explicitly to allow host networking)",
            config.source_display()
        );
    }

    let enforce_net_isolation =
        docker_cfg.block_local_network && docker_cfg.network.as_deref() != Some("none");

    let mut args = vec!["run".to_string(), "--rm".to_string()];
    if let Some(name) = docker_container_name {
        args.push("--name".to_string());
        args.push(name.to_string());
    }
    args.push("-i".to_string());

    if ctx.is_tty {
        args.push("-t".to_string());
    }

    let pass_kvm_gid = if docker_cfg.enable_kvm {
        ctx.kvm_gid
    } else {
        None
    };

    if !enforce_net_isolation {
        args.push("--user".to_string());
        args.push(format!("{}:{}", ctx.uid, ctx.gid));
        if let Some(kvm_gid) = pass_kvm_gid {
            args.push("--group-add".to_string());
            args.push(kvm_gid.to_string());
        }
    }

    if pass_kvm_gid.is_some() {
        args.push("--device".to_string());
        args.push("/dev/kvm:/dev/kvm".to_string());
    }

    if docker_cfg.cap_drop_all {
        args.push("--cap-drop=ALL".to_string());
        if enforce_net_isolation {
            // Granted briefly to `isolate-net-init` to install container-netns firewall rules
            // and drop all privileges/capabilities via `setpriv` before exec'ing the command.
            args.push("--cap-add=NET_ADMIN".to_string());
            args.push("--cap-add=SETUID".to_string());
            args.push("--cap-add=SETGID".to_string());
            args.push("--cap-add=SETPCAP".to_string());
        }
    } else if enforce_net_isolation {
        args.push("--cap-add=NET_ADMIN".to_string());
    }
    if docker_cfg.no_new_privileges {
        args.push("--security-opt=no-new-privileges:true".to_string());
    }
    if docker_cfg.read_only_rootfs {
        args.push("--read-only".to_string());
    }
    if let Some(shm_size) = docker_cfg
        .shm_size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--shm-size".to_string());
        args.push(shm_size.to_string());
    }
    if let Some(network) = &docker_cfg.network {
        args.push("--network".to_string());
        args.push(network.clone());
    }
    if enforce_net_isolation {
        for dns in &docker_cfg.dns {
            if !dns.trim().is_empty() {
                args.push("--dns".to_string());
                args.push(dns.trim().to_string());
            }
        }
    }

    // Set HOME to match host HOME so container-side tool config paths line up with mounts.
    args.push("-e".to_string());
    args.push(format!("HOME={}", ctx.home.display()));

    for (k, v) in env_map {
        args.push("-e".to_string());
        args.push(format!("{}={}", k, v));
    }

    if writable_home {
        let home_str = ctx.home.to_string_lossy();
        if home_str.contains(':') {
            bail!(
                "HOME path cannot contain ':' when mounting tmpfs ('{}')",
                home_str
            );
        }
        args.push("--tmpfs".to_string());
        args.push(format!(
            "{}:rw,uid={},gid={},mode=0700",
            home_str, ctx.uid, ctx.gid
        ));
    }

    match workdir_access {
        WorkdirAccess::ReadWrite => {
            push_docker_volume(&mut args, &ctx.cwd, &ctx.cwd, false)?;
            args.push("-w".to_string());
            args.push(ctx.cwd.display().to_string());
        }
        WorkdirAccess::ReadOnly => {
            push_docker_volume(&mut args, &ctx.cwd, &ctx.cwd, true)?;
            args.push("-w".to_string());
            args.push(ctx.cwd.display().to_string());
        }
        WorkdirAccess::None => {
            args.push("-w".to_string());
            args.push("/".to_string());
        }
    }

    if let Some(host_bin) = host_bin {
        push_docker_volume(&mut args, host_bin, Path::new(container_bin), true)?;
    }

    for m in mounts {
        push_docker_volume(&mut args, &m.source, &m.target, m.readonly)?;
    }

    for c in copies {
        push_docker_volume(&mut args, &c.source, &c.staging, true)?;
    }

    args.extend(docker_cfg.extra_args);
    args.push(docker_cfg.image);
    if enforce_net_isolation {
        args.push(ISOLATE_NET_INIT_PATH.to_string());
        args.push(ctx.uid.to_string());
        args.push(ctx.gid.to_string());
        if let Some(kvm_gid) = pass_kvm_gid {
            args.push("--extra-group".to_string());
            args.push(kvm_gid.to_string());
        }
        for ip in &ctx.host_non_private_ips {
            args.push("--block-ip".to_string());
            args.push(ip.to_string());
        }
        args.push("--".to_string());
    }
    push_container_command(
        &mut args,
        container_bin,
        copies,
        mcp_tunnels,
        host_port_tunnels,
        command_args,
    );

    Ok(Invocation {
        program: "docker".to_string(),
        args,
        create_dirs,
    })
}

fn push_docker_volume(
    args: &mut Vec<String>,
    source: &Path,
    target: &Path,
    readonly: bool,
) -> Result<()> {
    let src_str = source.to_string_lossy();
    let tgt_str = target.to_string_lossy();
    if src_str.contains(':') || tgt_str.contains(':') {
        bail!(
            "mount path cannot contain ':' when using docker -v ('{}' -> '{}')",
            src_str,
            tgt_str
        );
    }
    let spec = if readonly {
        format!("{}:{}:ro", src_str, tgt_str)
    } else {
        format!("{}:{}", src_str, tgt_str)
    };
    args.push("-v".to_string());
    args.push(spec);
    Ok(())
}

fn find_node_modules_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.file_name().is_some_and(|n| n == "node_modules") {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_bwrap_invocation(
    config: &Config,
    cmd_cfg: &CommandConfig,
    tool: ToolName,
    workdir_access: WorkdirAccess,
    host_bin: &Path,
    container_bin: &str,
    mounts: &[ResolvedMount],
    copies: &[ResolvedCopy],
    mcp_tunnels: &[McpTunnelSpec],
    host_port_tunnels: &[HostPortTunnelSpec],
    create_dirs: Vec<PathBuf>,
    env_map: &BTreeMap<String, String>,
    command_args: &[String],
    ctx: &HostContext,
) -> Result<Invocation> {
    let bwrap_cfg = config.bwrap.with_overrides(cmd_cfg.bwrap.as_ref());
    let mut args = vec![
        "--die-with-parent".to_string(),
        "--unshare-user".to_string(),
        "--unshare-pid".to_string(),
        "--unshare-ipc".to_string(),
        "--unshare-uts".to_string(),
        "--uid".to_string(),
        ctx.uid.to_string(),
        "--gid".to_string(),
        ctx.gid.to_string(),
    ];

    if !bwrap_cfg.share_net {
        args.push("--unshare-net".to_string());
    }

    args.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"].map(str::to_string));

    append_bwrap_system_dir(&mut args, "/usr");
    for top in ["/bin", "/lib", "/lib64", "/sbin"] {
        append_bwrap_system_dir(&mut args, top);
    }

    for etc_path in [
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/nsswitch.conf",
        "/etc/passwd",
        "/etc/group",
        "/etc/ssl",
    ] {
        let p = Path::new(etc_path);
        if p.exists() {
            args.push("--ro-bind".to_string());
            args.push(etc_path.to_string());
            args.push(etc_path.to_string());
        }
    }

    // For `pi` installed as an npm package, executing a single bind-mounted JS entrypoint under
    // `/run/isolate-bin/pi` breaks relative module imports. Keep its real path when under `/usr`
    // (already ro-bound) or ro-bind its enclosing `node_modules` directory.
    let (exec_bin, extra_ro_bind_dir, bind_single_bin) = if tool == ToolName::Pi {
        if host_bin.starts_with("/usr") {
            (host_bin.display().to_string(), None, false)
        } else if let Some(nm_dir) = find_node_modules_ancestor(host_bin) {
            (host_bin.display().to_string(), Some(nm_dir), false)
        } else {
            (container_bin.to_string(), None, true)
        }
    } else {
        (container_bin.to_string(), None, true)
    };

    // Shadow the user's real home directory with an empty tmpfs so only explicit mounts are visible.
    args.push("--tmpfs".to_string());
    args.push(ctx.home.display().to_string());
    if bind_single_bin && exec_bin.starts_with("/run/isolate-bin/") {
        args.push("--tmpfs".to_string());
        args.push("/run/isolate-bin".to_string());
    }

    match workdir_access {
        WorkdirAccess::ReadWrite => {
            args.push("--bind".to_string());
            args.push(ctx.cwd.display().to_string());
            args.push(ctx.cwd.display().to_string());
            args.push("--chdir".to_string());
            args.push(ctx.cwd.display().to_string());
        }
        WorkdirAccess::ReadOnly => {
            args.push("--ro-bind".to_string());
            args.push(ctx.cwd.display().to_string());
            args.push(ctx.cwd.display().to_string());
            args.push("--chdir".to_string());
            args.push(ctx.cwd.display().to_string());
        }
        WorkdirAccess::None => {
            args.push("--chdir".to_string());
            args.push("/".to_string());
        }
    }

    if let Some(nm_dir) = extra_ro_bind_dir {
        args.push("--ro-bind".to_string());
        args.push(nm_dir.display().to_string());
        args.push(nm_dir.display().to_string());
    } else if bind_single_bin {
        args.push("--ro-bind".to_string());
        args.push(host_bin.display().to_string());
        args.push(exec_bin.clone());
    }

    for m in mounts {
        args.push(if m.readonly { "--ro-bind" } else { "--bind" }.to_string());
        args.push(m.source.display().to_string());
        args.push(m.target.display().to_string());
    }

    if !copies.is_empty() {
        args.push("--tmpfs".to_string());
        args.push("/run/isolate-seed".to_string());
        for c in copies {
            args.push("--ro-bind".to_string());
            args.push(c.source.display().to_string());
            args.push(c.staging.display().to_string());
        }
    }

    args.push("--clearenv".to_string());
    args.push("--setenv".to_string());
    args.push("HOME".to_string());
    args.push(ctx.home.display().to_string());
    args.push("--setenv".to_string());
    args.push("PATH".to_string());
    args.push(format!(
        "/run/isolate-bin:{COMMS_SOCKET_CONTAINER_DIR}:/usr/local/bin:/usr/bin:/bin"
    ));

    for (k, v) in env_map {
        args.push("--setenv".to_string());
        args.push(k.clone());
        args.push(v.clone());
    }

    args.extend(bwrap_cfg.extra_args);
    args.push("--".to_string());
    push_container_command(
        &mut args,
        &exec_bin,
        copies,
        mcp_tunnels,
        host_port_tunnels,
        command_args,
    );

    Ok(Invocation {
        program: "bwrap".to_string(),
        args,
        create_dirs,
    })
}

fn append_bwrap_system_dir(args: &mut Vec<String>, path: &str) {
    let p = Path::new(path);
    let Ok(meta) = fs::symlink_metadata(p) else {
        return;
    };
    if meta.file_type().is_symlink() {
        if let Ok(target) = fs::read_link(p) {
            args.push("--symlink".to_string());
            args.push(target.display().to_string());
            args.push(path.to_string());
        }
    } else if meta.is_dir() {
        args.push("--ro-bind".to_string());
        args.push(path.to_string());
        args.push(path.to_string());
    }
}

pub fn shell_escape(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@+".contains(&b))
    {
        return s.to_string();
    }
    let escaped = s.replace('\'', "'\"'\"'");
    format!("'{}'", escaped)
}
