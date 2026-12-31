use crate::isolate::runner::{ExtraMount, HostContext, InvocationOverrides};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Container path where host-port-forwarding Unix sockets and helper script are bind-mounted.
pub const HOST_PORT_SOCKET_CONTAINER_DIR: &str = "/run/isolate-ports";

/// Container path to the staged Node.js loopback-to-Unix-socket port forwarder script.
pub const HOST_PORT_TUNNEL_SCRIPT_CONTAINER_PATH: &str = "/run/isolate-ports/port-tunnel.js";

/// Maximum safe byte length for Unix domain socket paths (`sockaddr_un.sun_path` is 108 bytes on Linux).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

static PORT_STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Node.js loopback TCP-to-Unix-socket forwarder staged into `/run/isolate-ports/port-tunnel.js`
/// so isolated Docker containers with `block_local_network: true` can reach explicitly forwarded
/// host ports (such as a host `llama-cpp` server on port `9931`) via `127.0.0.1:<port>` or
/// `localhost:<port>` without opening general host or LAN access.
pub const HOST_PORT_TUNNEL_SCRIPT: &str = r#"#!/usr/bin/env node
'use strict';

const fs = require('fs');
const net = require('net');

const readyFile = process.argv[2];
const specs = process.argv.slice(3);

if (!readyFile || specs.length === 0) {
  process.stderr.write('port-tunnel: usage: port-tunnel.js <ready-file> <port>:<socket-path>...\n');
  process.exit(1);
}

let pending = 0;
let readyWritten = false;
const servers = [];

function markSettled() {
  pending -= 1;
  if (pending === 0 && !readyWritten) {
    readyWritten = true;
    fs.writeFileSync(readyFile, 'ready\n');
  }
}

function makeConnectionHandler(socketPath) {
  return (client) => {
    client.setNoDelay(true);
    const upstream = net.createConnection({ path: socketPath, allowHalfOpen: true });
    const cleanup = () => {
      client.destroy();
      upstream.destroy();
    };
    client.on('error', cleanup);
    upstream.on('error', cleanup);
    client.pipe(upstream);
    upstream.pipe(client);
  };
}

for (const spec of specs) {
  const sep = spec.indexOf(':');
  if (sep <= 0) {
    process.stderr.write(`port-tunnel: invalid spec '${spec}'\n`);
    process.exit(1);
  }
  const port = Number.parseInt(spec.slice(0, sep), 10);
  const socketPath = spec.slice(sep + 1);
  if (!Number.isInteger(port) || port <= 0 || port > 65535 || !socketPath) {
    process.stderr.write(`port-tunnel: invalid spec '${spec}'\n`);
    process.exit(1);
  }

  const onConn = makeConnectionHandler(socketPath);

  // Required IPv4 loopback listener (127.0.0.1:<port>).
  pending += 1;
  const v4 = net.createServer({ allowHalfOpen: true }, onConn);
  v4.on('error', (err) => {
    process.stderr.write(`port-tunnel: failed listening on 127.0.0.1:${port}: ${err.message}\n`);
    process.exit(1);
  });
  v4.listen(port, '127.0.0.1', () => {
    markSettled();
  });
  servers.push(v4);

  // Best-effort IPv6 loopback listener ([::1]:<port>) so clients resolving `localhost` to `::1`
  // also succeed when IPv6 is enabled in the container.
  pending += 1;
  let v6Settled = false;
  const v6 = net.createServer({ allowHalfOpen: true }, onConn);
  v6.on('error', () => {
    if (!v6Settled) {
      v6Settled = true;
      markSettled();
    }
  });
  v6.listen({ host: '::1', port, ipv6Only: true }, () => {
    if (!v6Settled) {
      v6Settled = true;
      servers.push(v6);
      markSettled();
    }
  });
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

/// Container-side loopback TCP port forwarded to a mounted host Unix domain socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPortTunnelSpec {
    pub local_port: u16,
    pub socket_path: PathBuf,
}

/// Validates and deduplicates configured host ports, preserving first-seen order.
pub fn validate_and_dedup_ports(ports: &[u16]) -> Result<Vec<u16>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ports.len());
    for &port in ports {
        if port == 0 {
            bail!("invalid forward_host_ports entry '0': port must be between 1 and 65535");
        }
        if seen.insert(port) {
            out.push(port);
        }
    }
    Ok(out)
}

/// Computes a short private staging directory path under `$XDG_RUNTIME_DIR` (or temp dir) so
/// Unix domain socket paths stay comfortably under Linux's 108-byte `sun_path` limit and never
/// contain `:` (which Docker `-v` rejects).
pub fn allocate_host_port_staging_dir_path(ctx: &HostContext) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() & 0xffff_ffff) as u32)
        .unwrap_or(0);
    let seq = PORT_STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir_name = format!("ai-p-{:x}-{:x}-{:x}", std::process::id(), nanos, seq);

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
        let probe = candidate.join("65535.sock");
        if !candidate.to_string_lossy().contains(':')
            && probe.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES
        {
            return candidate;
        }
    }

    PathBuf::from("/tmp").join(dir_name)
}

/// Non-mutating `--dry-run` host port forwarding plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPortForwardDryRunPlan {
    pub sockets_dir: Option<PathBuf>,
    pub tunnels: Vec<HostPortTunnelSpec>,
    pub ports: Vec<u16>,
}

impl HostPortForwardDryRunPlan {
    /// Applies the planned `/run/isolate-ports` mount and tunnel specs to `overrides`.
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if let Some(ref sock_dir) = self.sockets_dir {
            overrides.extra_mounts.push(ExtraMount {
                source: sock_dir.clone(),
                target: PathBuf::from(HOST_PORT_SOCKET_CONTAINER_DIR),
                readonly: false,
            });
            overrides
                .host_port_tunnels
                .extend(self.tunnels.iter().cloned());
        }
    }

    /// Formats a human-readable summary of forwarded ports, if any.
    pub fn summary_line(&self) -> Option<String> {
        format_ports_summary(&self.ports)
    }
}

/// Builds a non-mutating `--dry-run` forwarding plan for `ports` without creating files or sockets.
pub fn plan_host_port_forwarding_dry_run(
    ports: &[u16],
    ctx: &HostContext,
) -> Result<HostPortForwardDryRunPlan> {
    let unique_ports = validate_and_dedup_ports(ports)?;
    if unique_ports.is_empty() {
        return Ok(HostPortForwardDryRunPlan {
            sockets_dir: None,
            tunnels: Vec::new(),
            ports: Vec::new(),
        });
    }

    let placeholder_dir = allocate_host_port_staging_dir_path(ctx);
    let tunnels = unique_ports
        .iter()
        .map(|&port| HostPortTunnelSpec {
            local_port: port,
            socket_path: PathBuf::from(format!("{HOST_PORT_SOCKET_CONTAINER_DIR}/{port}.sock")),
        })
        .collect();

    Ok(HostPortForwardDryRunPlan {
        sockets_dir: Some(placeholder_dir),
        tunnels,
        ports: unique_ports,
    })
}

/// RAII guard owning the private staging directory, staged `port-tunnel.js` helper, and host-side
/// Unix-socket-to-TCP proxy threads forwarding configured host ports into containers.
/// Automatically shuts down all proxies and deletes temporary files when dropped.
pub struct StagedHostPortForwards {
    sockets_dir: Option<PathBuf>,
    tunnels: Vec<HostPortTunnelSpec>,
    ports: Vec<u16>,
    shutdown: Arc<AtomicBool>,
    host_socket_paths: Vec<PathBuf>,
    listener_threads: Vec<thread::JoinHandle<()>>,
}

impl StagedHostPortForwards {
    /// Applies the `/run/isolate-ports` mount and tunnel specs to `overrides` so every container
    /// launched from it can reach the forwarded host ports on container loopback (`127.0.0.1:<port>`
    /// / `localhost:<port>`).
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if let Some(ref sock_dir) = self.sockets_dir {
            overrides.extra_mounts.push(ExtraMount {
                source: sock_dir.clone(),
                target: PathBuf::from(HOST_PORT_SOCKET_CONTAINER_DIR),
                readonly: false,
            });
            overrides
                .host_port_tunnels
                .extend(self.tunnels.iter().cloned());
        }
    }

    /// Host directory containing the forwarding Unix sockets and `port-tunnel.js`.
    pub fn sockets_dir(&self) -> &Path {
        self.sockets_dir
            .as_deref()
            .expect("StagedHostPortForwards always has a sockets_dir")
    }

    /// Forwarded host TCP ports.
    pub fn ports(&self) -> &[u16] {
        &self.ports
    }

    /// Formats a human-readable summary of forwarded ports, if any.
    pub fn summary_line(&self) -> Option<String> {
        format_ports_summary(&self.ports)
    }
}

impl Drop for StagedHostPortForwards {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for sock in &self.host_socket_paths {
            let _ = UnixStream::connect(sock);
        }
        for handle in self.listener_threads.drain(..) {
            let _ = handle.join();
        }
        if let Some(dir) = self.sockets_dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn format_ports_summary(ports: &[u16]) -> Option<String> {
    if ports.is_empty() {
        return None;
    }
    let items: Vec<String> = ports
        .iter()
        .map(|p| format!("127.0.0.1:{p} -> host:{p}"))
        .collect();
    Some(items.join(", "))
}

/// Creates a private `0700` host socket directory, stages `port-tunnel.js`, and starts host-side
/// Unix-socket-to-TCP proxy listeners for every port in `ports`.
///
/// Connections to the host target port are dialed lazily when a container opens a connection, so
/// starting forwarding succeeds even if the host service (e.g. `llama-cpp` on port `9931`) is not
/// yet listening at container startup.
pub fn prepare_host_port_forwarding(
    ports: &[u16],
    ctx: &HostContext,
) -> Result<Option<StagedHostPortForwards>> {
    let unique_ports = validate_and_dedup_ports(ports)?;
    if unique_ports.is_empty() {
        return Ok(None);
    }

    let sockets_dir = allocate_host_port_staging_dir_path(ctx);
    fs::create_dir_all(&sockets_dir).with_context(|| {
        format!(
            "failed to create host port forwarding socket directory '{}'",
            sockets_dir.display()
        )
    })?;
    fs::set_permissions(&sockets_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "failed to restrict permissions on host port forwarding socket directory '{}'",
            sockets_dir.display()
        )
    })?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let mut host_socket_paths = Vec::with_capacity(unique_ports.len());
    let mut listener_threads = Vec::with_capacity(unique_ports.len());
    let mut tunnels = Vec::with_capacity(unique_ports.len());

    let setup_result: Result<()> = (|| {
        let script_path = sockets_dir.join("port-tunnel.js");
        fs::write(&script_path, HOST_PORT_TUNNEL_SCRIPT.as_bytes()).with_context(|| {
            format!(
                "failed to write host port tunnel helper script '{}'",
                script_path.display()
            )
        })?;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;

        for &port in &unique_ports {
            let host_sock = sockets_dir.join(format!("{port}.sock"));
            let container_sock = PathBuf::from(format!("{HOST_PORT_SOCKET_CONTAINER_DIR}/{port}.sock"));

            let listener = UnixListener::bind(&host_sock).with_context(|| {
                format!(
                    "failed to bind host port forwarding Unix socket '{}'",
                    host_sock.display()
                )
            })?;
            fs::set_permissions(&host_sock, fs::Permissions::from_mode(0o660))?;

            let shutdown_flag = Arc::clone(&shutdown);
            let handle = thread::spawn(move || {
                run_unix_to_host_port_loop(listener, port, shutdown_flag);
            });

            host_socket_paths.push(host_sock);
            listener_threads.push(handle);
            tunnels.push(HostPortTunnelSpec {
                local_port: port,
                socket_path: container_sock,
            });
        }

        Ok(())
    })();

    if let Err(err) = setup_result {
        shutdown.store(true, Ordering::SeqCst);
        for sock in &host_socket_paths {
            let _ = UnixStream::connect(sock);
        }
        for handle in listener_threads {
            let _ = handle.join();
        }
        let _ = fs::remove_dir_all(&sockets_dir);
        return Err(err);
    }

    Ok(Some(StagedHostPortForwards {
        sockets_dir: Some(sockets_dir),
        tunnels,
        ports: unique_ports,
        shutdown,
        host_socket_paths,
        listener_threads,
    }))
}

fn run_unix_to_host_port_loop(listener: UnixListener, target_port: u16, shutdown: Arc<AtomicBool>) {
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
        thread::spawn(move || {
            let _ = proxy_unix_to_host_port(unix_stream, target_port);
        });
    }
}

fn connect_host_loopback(port: u16) -> io::Result<TcpStream> {
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    match TcpStream::connect_timeout(&v4, FORWARD_CONNECT_TIMEOUT) {
        Ok(stream) => Ok(stream),
        Err(v4_err) => {
            let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
            TcpStream::connect_timeout(&v6, FORWARD_CONNECT_TIMEOUT).map_err(|_| v4_err)
        }
    }
}

fn proxy_unix_to_host_port(unix_stream: UnixStream, target_port: u16) -> io::Result<()> {
    let tcp_stream = connect_host_loopback(target_port)?;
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
