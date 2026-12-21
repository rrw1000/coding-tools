use crate::isolate::config::{BackendKind, Config};
use crate::isolate::image::{
    ISOLATE_COMMS_CLI_SCRIPT, ISOLATE_COMMS_SERVER_PATH, ISOLATE_COMMS_SERVER_SCRIPT,
};
use crate::isolate::runner::{
    resolve_commdir, HostContext, Invocation, COMMS_CONTAINER_PATH, COMMS_SOCKET_CONTAINER_DIR,
    COMMS_SOCKET_CONTAINER_PATH,
};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Filename of the Unix domain socket inside `/run/isolate-comms`.
pub const COMMS_SOCKET_FILENAME: &str = "comms.sock";

/// Filename of the progressive JSON communications log inside `commdir` (`/comms/comms.json`).
pub const COMMS_LOG_FILENAME: &str = "comms.json";

const HEALTH_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(50);

static COMMS_RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Plan for launching the containerized inter-agent communication server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsServerPlan {
    pub invocation: Invocation,
    pub container_name: Option<String>,
    pub commdir: PathBuf,
    pub socket_dir: PathBuf,
}

/// Running containerized communication server; automatically stopped and cleaned up on drop.
pub struct CommsServerGuard {
    child: Option<Child>,
    container_name: Option<String>,
    socket_dir: PathBuf,
    commdir: PathBuf,
    stdout_thread: Option<thread::JoinHandle<()>>,
}

impl CommsServerGuard {
    /// Host directory containing `comms.sock` to bind-mount at `/run/isolate-comms` in agents.
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// Host directory where all agent messages are logged by the comms server.
    pub fn commdir(&self) -> &Path {
        &self.commdir
    }
}

impl Drop for CommsServerGuard {
    fn drop(&mut self) {
        if let Some(name) = &self.container_name {
            let _ = Command::new("docker")
                .args(["stop", "-t", "2", name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_dir_all(&self.socket_dir);
    }
}

/// Maximum safe byte length for a Unix domain socket path (`sockaddr_un.sun_path` is 108 bytes on Linux).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

/// Computes a unique private socket directory path under `$XDG_RUNTIME_DIR` (or temp dir),
/// keeping `<dir>/comms.sock` safely under the OS Unix-socket path length limit.
pub fn allocate_socket_dir_path(ctx: &HostContext) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() & 0xffff_ffff) as u32)
        .unwrap_or(0);
    let seq = COMMS_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir_name = format!("ai-c-{:x}-{:x}-{:x}", std::process::id(), nanos, seq);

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
        if candidate.join(COMMS_SOCKET_FILENAME).as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return candidate;
        }
    }

    PathBuf::from("/tmp").join(dir_name)
}

fn unique_container_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COMMS_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("ai-comms-{}-{nanos}-{seq}", std::process::id())
}

/// Builds the container `Invocation` for the inter-agent communication server.
///
/// The comms server container runs with `--network none` (or `--unshare-net` for `bwrap`),
/// mounts `<commdir>` read-write at `/comms`, and listens on `/run/isolate-comms/comms.sock`.
/// Agent containers mount ONLY `/run/isolate-comms` so all inter-agent communication flows
/// through the server and is logged in `<commdir>`.
pub fn build_comms_server_plan(
    config: &Config,
    backend_override: Option<BackendKind>,
    docker_image_override: Option<&str>,
    commdir: &Path,
    socket_dir: &Path,
    ctx: &HostContext,
) -> Result<CommsServerPlan> {
    let (resolved_commdir, needs_create) = resolve_commdir(commdir)?;
    let mut create_dirs = Vec::new();
    if needs_create {
        create_dirs.push(resolved_commdir.clone());
    }

    let backend = backend_override.unwrap_or(config.backend);
    match backend {
        BackendKind::Docker => {
            let image = docker_image_override
                .map(str::to_string)
                .unwrap_or_else(|| config.docker.image.clone());
            let container_name = unique_container_name();
            let commdir_str = resolved_commdir.to_string_lossy();
            let sockdir_str = socket_dir.to_string_lossy();
            if commdir_str.contains(':') || sockdir_str.contains(':') {
                bail!("commdir and socket directory paths cannot contain ':' when using docker -v");
            }
            let args = vec![
                "run".to_string(),
                "--rm".to_string(),
                "--name".to_string(),
                container_name.clone(),
                "--network".to_string(),
                "none".to_string(),
                "--user".to_string(),
                format!("{}:{}", ctx.uid, ctx.gid),
                "--cap-drop=ALL".to_string(),
                "--security-opt=no-new-privileges:true".to_string(),
                "-v".to_string(),
                format!("{commdir_str}:{COMMS_CONTAINER_PATH}"),
                "-v".to_string(),
                format!("{sockdir_str}:{COMMS_SOCKET_CONTAINER_DIR}"),
                image,
                ISOLATE_COMMS_SERVER_PATH.to_string(),
                "--socket".to_string(),
                COMMS_SOCKET_CONTAINER_PATH.to_string(),
                "--log-dir".to_string(),
                COMMS_CONTAINER_PATH.to_string(),
            ];
            Ok(CommsServerPlan {
                invocation: Invocation {
                    program: "docker".to_string(),
                    args,
                    create_dirs,
                },
                container_name: Some(container_name),
                commdir: resolved_commdir,
                socket_dir: socket_dir.to_path_buf(),
            })
        }
        BackendKind::Bwrap => {
            let mut args = vec![
                "--die-with-parent".to_string(),
                "--unshare-user".to_string(),
                "--unshare-pid".to_string(),
                "--unshare-ipc".to_string(),
                "--unshare-uts".to_string(),
                "--unshare-net".to_string(),
                "--uid".to_string(),
                ctx.uid.to_string(),
                "--gid".to_string(),
                ctx.gid.to_string(),
                "--proc".to_string(),
                "/proc".to_string(),
                "--dev".to_string(),
                "/dev".to_string(),
                "--tmpfs".to_string(),
                "/tmp".to_string(),
            ];
            for sys_dir in ["/usr", "/bin", "/lib", "/lib64", "/sbin"] {
                let p = Path::new(sys_dir);
                if let Ok(meta) = fs::symlink_metadata(p) {
                    if meta.file_type().is_symlink() {
                        if let Ok(target) = fs::read_link(p) {
                            args.push("--symlink".to_string());
                            args.push(target.display().to_string());
                            args.push(sys_dir.to_string());
                        }
                    } else if meta.is_dir() {
                        args.push("--ro-bind".to_string());
                        args.push(sys_dir.to_string());
                        args.push(sys_dir.to_string());
                    }
                }
            }
            args.extend([
                "--bind".to_string(),
                resolved_commdir.display().to_string(),
                COMMS_CONTAINER_PATH.to_string(),
                "--bind".to_string(),
                socket_dir.display().to_string(),
                COMMS_SOCKET_CONTAINER_DIR.to_string(),
                "--clearenv".to_string(),
                "--setenv".to_string(),
                "PATH".to_string(),
                "/usr/local/bin:/usr/bin:/bin".to_string(),
                "--".to_string(),
                format!("{COMMS_SOCKET_CONTAINER_DIR}/isolate-comms-server"),
                "--socket".to_string(),
                COMMS_SOCKET_CONTAINER_PATH.to_string(),
                "--log-dir".to_string(),
                COMMS_CONTAINER_PATH.to_string(),
            ]);
            Ok(CommsServerPlan {
                invocation: Invocation {
                    program: "bwrap".to_string(),
                    args,
                    create_dirs,
                },
                container_name: None,
                commdir: resolved_commdir,
                socket_dir: socket_dir.to_path_buf(),
            })
        }
    }
}

/// Starts the containerized communication server and waits until its `/health` endpoint responds
/// on the Unix domain socket, forwarding every message logged by the server to `stderr`.
pub fn start_comms_server(
    config: &Config,
    backend_override: Option<BackendKind>,
    docker_image_override: Option<&str>,
    commdir: &Path,
    ctx: &HostContext,
) -> Result<CommsServerGuard> {
    start_comms_server_with_log(
        config,
        backend_override,
        docker_image_override,
        commdir,
        ctx,
        Box::new(io::stderr()),
    )
}

/// Starts the containerized communication server, waits until its `/health` endpoint responds
/// on the Unix domain socket, and streams every message logged by the server to `log_sink`.
pub fn start_comms_server_with_log(
    config: &Config,
    backend_override: Option<BackendKind>,
    docker_image_override: Option<&str>,
    commdir: &Path,
    ctx: &HostContext,
    log_sink: Box<dyn Write + Send>,
) -> Result<CommsServerGuard> {
    let socket_dir = allocate_socket_dir_path(ctx);
    fs::create_dir_all(&socket_dir).with_context(|| {
        format!(
            "failed to create comms socket directory '{}'",
            socket_dir.display()
        )
    })?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "failed to restrict permissions on comms socket directory '{}'",
            socket_dir.display()
        )
    })?;

    let plan = match build_comms_server_plan(
        config,
        backend_override,
        docker_image_override,
        commdir,
        &socket_dir,
        ctx,
    ) {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_dir_all(&socket_dir);
            return Err(e);
        }
    };

    if let Err(e) = plan.invocation.ensure_create_dirs() {
        let _ = fs::remove_dir_all(&socket_dir);
        return Err(e);
    }

    // For bwrap containers (which don't use the `isolate` Docker image), stage the server and CLI
    // helper scripts into `socket_dir` so both server and agent containers can execute them.
    if plan.container_name.is_none() {
        if let Err(e) = stage_bwrap_comms_scripts(&socket_dir) {
            let _ = fs::remove_dir_all(&socket_dir);
            return Err(e);
        }
    }

    let mut child = Command::new(&plan.invocation.program)
        .args(&plan.invocation.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| {
            let _ = fs::remove_dir_all(&socket_dir);
            format!(
                "failed to start communication server container via '{}'",
                plan.invocation.program
            )
        })?;

    let socket_path = socket_dir.join(COMMS_SOCKET_FILENAME);
    let deadline = Instant::now() + HEALTH_WAIT_TIMEOUT;
    loop {
        if probe_health(&socket_path) {
            let stdout_thread = child
                .stdout
                .take()
                .map(|stdout| spawn_stdout_forwarder(stdout, log_sink));
            return Ok(CommsServerGuard {
                child: Some(child),
                container_name: plan.container_name,
                socket_dir,
                commdir: plan.commdir,
                stdout_thread,
            });
        }

        if let Some(status) = child.try_wait().context("failed polling comms server")? {
            let mut stderr_msg = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr_msg);
            }
            let _ = fs::remove_dir_all(&socket_dir);
            let detail = stderr_msg.trim();
            if detail.is_empty() {
                bail!(
                    "communication server container exited early ({status}) before becoming ready"
                );
            } else {
                bail!(
                    "communication server container exited early ({status}): {detail}"
                );
            }
        }

        if Instant::now() >= deadline {
            let mut guard = CommsServerGuard {
                child: Some(child),
                container_name: plan.container_name,
                socket_dir,
                commdir: plan.commdir,
                stdout_thread: None,
            };
            let mut stderr_msg = String::new();
            if let Some(ref mut ch) = guard.child {
                let _ = ch.kill();
                let _ = ch.wait();
                if let Some(mut err) = ch.stderr.take() {
                    let _ = err.read_to_string(&mut stderr_msg);
                }
            }
            drop(guard);
            let detail = stderr_msg.trim();
            if detail.is_empty() {
                bail!("timed out waiting for communication server container to become ready");
            } else {
                bail!(
                    "timed out waiting for communication server container to become ready: {detail}"
                );
            }
        }

        thread::sleep(HEALTH_POLL_INTERVAL);
    }
}

fn spawn_stdout_forwarder(
    stdout: ChildStdout,
    mut sink: Box<dyn Write + Send>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    if sink.write_all(&buf).is_err() {
                        break;
                    }
                    let _ = sink.flush();
                }
                Err(_) => break,
            }
        }
    })
}

fn stage_bwrap_comms_scripts(socket_dir: &Path) -> Result<()> {
    for (name, content) in [
        ("isolate-comms-server", ISOLATE_COMMS_SERVER_SCRIPT),
        ("comms", ISOLATE_COMMS_CLI_SCRIPT),
    ] {
        let p = socket_dir.join(name);
        fs::write(&p, content.as_bytes())
            .with_context(|| format!("failed to write comms script '{}'", p.display()))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod comms script '{}'", p.display()))?;
    }
    Ok(())
}

/// Performs a lightweight HTTP `GET /health` over the Unix domain socket at `socket_path`.
pub fn probe_health(socket_path: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut resp = [0u8; 64];
    match stream.read(&mut resp) {
        Ok(n) if n > 0 => {
            let head = String::from_utf8_lossy(&resp[..n]);
            head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
        }
        _ => false,
    }
}
