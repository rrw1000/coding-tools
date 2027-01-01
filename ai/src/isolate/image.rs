use crate::isolate::build_cache::{
    BuildCacheServer, AI_BUILD_CACHE_HELPER_PATH, AI_BUILD_CACHE_HELPER_SCRIPT,
    AI_BUILD_CACHE_TOKEN_ARG, AI_BUILD_CACHE_URL_ARG,
};
use crate::isolate::config::{
    default_cache_dir, ubuntu_image, DEFAULT_ISOLATE_IMAGE, DEFAULT_UBUNTU_VERSION,
};
use crate::isolate::runner::shell_escape;
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Path inside the `isolate` Docker image where the network firewall init helper is installed.
pub const ISOLATE_NET_INIT_PATH: &str = "/usr/local/sbin/isolate-net-init";

/// Docker image label set on `isolate` images that include `ISOLATE_NET_INIT_PATH`.
pub const ISOLATE_NET_INIT_LABEL: &str = "ai.isolate.net_init";

/// Path inside the `isolate` Docker image where the inter-agent communication server is installed.
pub const ISOLATE_COMMS_SERVER_PATH: &str = "/usr/local/sbin/isolate-comms-server";

/// Path inside the `isolate` Docker image where the inter-agent communication CLI client is installed.
pub const ISOLATE_COMMS_CLI_PATH: &str = "/usr/local/bin/comms";

/// Docker image label set on `isolate` images that include the communication server and CLI.
pub const ISOLATE_COMMS_LABEL: &str = "ai.isolate.comms";

/// Docker image label set on `isolate` images that include captive Chromium, Playwright, and visual verification tools.
pub const ISOLATE_BROWSER_LABEL: &str = "ai.isolate.browser";

/// Shared world-readable directory inside the `isolate` image where Playwright installs its captive browsers.
pub const PLAYWRIGHT_BROWSERS_PATH: &str = "/usr/local/share/ms-playwright";

/// Path inside the `isolate` Docker image where the captive Chromium wrapper is installed.
pub const ISOLATE_CHROME_WRAPPER_PATH: &str = "/usr/local/bin/chromium";

/// Path inside the `isolate` Docker image where the visual web-app verification CLI is installed.
pub const ISOLATE_WEBCHECK_CLI_PATH: &str = "/usr/local/bin/webcheck";

/// Docker image label set on `isolate` images that include the Android SDK, headless emulator, and AVD.
pub const ISOLATE_ANDROID_LABEL: &str = "ai.isolate.android";

/// Path inside the `isolate` Docker image where the Android SDK is installed.
pub const ANDROID_HOME_PATH: &str = "/usr/local/android-sdk";

/// World-readable template directory inside the `isolate` image containing the pre-baked AVD.
pub const ANDROID_AVD_TEMPLATE_DIR: &str = "/usr/local/share/android-avd";

/// Default pre-baked AVD name inside the `isolate` image.
pub const ANDROID_DEFAULT_AVD_NAME: &str = "isolate_pixel";

/// Default Android API level installed inside the `isolate` image.
pub const ANDROID_DEFAULT_API_LEVEL: &str = "35";

/// Path inside the `isolate` Docker image where the Android emulator helper CLI is installed.
pub const ISOLATE_ANDROID_EMU_CLI_PATH: &str = "/usr/local/bin/android-emu";

/// Docker image label set on `isolate` images that include the Pi coding agent (`pi`).
pub const ISOLATE_PI_LABEL: &str = "ai.isolate.pi";

/// Path inside the `isolate` Docker image where the Pi coding agent (`pi`) is installed.
pub const ISOLATE_PI_BIN_PATH: &str = "/usr/local/bin/pi";

/// Docker image label set on `isolate` images that include the ARM64 Rust cross-compilation toolchain.
pub const ISOLATE_RUST_ARM64_LABEL: &str = "ai.isolate.rust_arm64";

/// Rust target triple for dynamically linked 64-bit ARM Linux (Raspberry Pi OS 64-bit / Debian / Ubuntu).
pub const RUST_ARM64_GNU_TARGET: &str = "aarch64-unknown-linux-gnu";

/// Rust target triple for statically linked 64-bit ARM Linux (portable across Raspberry Pi OS glibc versions).
pub const RUST_ARM64_MUSL_TARGET: &str = "aarch64-unknown-linux-musl";

/// Cross-linker / C compiler binary used for ARM64 Rust cross-compilation inside the `isolate` image.
pub const RUST_ARM64_LINKER: &str = "aarch64-linux-gnu-gcc";

/// POSIX shell init script baked into the `isolate` Docker image.
///
/// Configures outbound firewall rules inside the container's network namespace to block
/// access to the host machine and all local/private/link-local/multicast networks while
/// allowing public internet connections, then drops all privileges and capabilities via
/// `setpriv` before `exec`ing the target command. Fails closed if firewall setup fails.
pub const ISOLATE_NET_INIT_SCRIPT: &str = r#"#!/bin/sh
set -eu

if [ "$#" -lt 4 ]; then
    echo "isolate-net-init: usage: isolate-net-init <uid> <gid> [--extra-group <gid> ...] [--block-ip <ip> ...] -- <cmd> [args...]" >&2
    exit 1
fi

target_uid="$1"
target_gid="$2"
shift 2

extra_v4=""
extra_v6=""
extra_groups=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --extra-group)
            shift
            if [ "$#" -eq 0 ]; then
                echo "isolate-net-init: missing value for --extra-group" >&2
                exit 1
            fi
            gid_val="$1"
            shift
            if [ -z "$extra_groups" ]; then
                extra_groups="$gid_val"
            else
                extra_groups="$extra_groups,$gid_val"
            fi
            ;;
        --block-ip)
            shift
            if [ "$#" -eq 0 ]; then
                echo "isolate-net-init: missing value for --block-ip" >&2
                exit 1
            fi
            ip_val="$1"
            shift
            case "$ip_val" in
                *:*) extra_v6="$extra_v6 $ip_val" ;;
                *)   extra_v4="$extra_v4 $ip_val" ;;
            esac
            ;;
        --)
            shift
            break
            ;;
        *)
            echo "isolate-net-init: unexpected argument: $1" >&2
            exit 1
            ;;
    esac
done

if [ "$#" -eq 0 ]; then
    echo "isolate-net-init: missing command after --" >&2
    exit 1
fi

BLOCK_V4="0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.0.0.0/24 192.0.2.0/24 192.168.0.0/16 198.18.0.0/15 198.51.100.0/24 203.0.113.0/24 224.0.0.0/4 240.0.0.0/4"
BLOCK_V6="::/128 ::1/128 ::ffff:0.0.0.0/104 ::ffff:10.0.0.0/104 ::ffff:100.64.0.0/106 ::ffff:127.0.0.0/104 ::ffff:169.254.0.0/112 ::ffff:172.16.0.0/108 ::ffff:192.168.0.0/112 ::ffff:224.0.0.0/100 ::ffff:240.0.0.0/100 64:ff9b:1::/48 100::/64 fc00::/7 fe80::/10 fec0::/10 ff00::/8"

# Also dynamically block the container's default gateway(s) and directly connected bridge subnet(s)
# so custom non-RFC1918 Docker subnets and the host bridge IP are always blocked.
if command -v ip >/dev/null 2>&1; then
    for gw in $(ip -4 route show default 2>/dev/null | awk '$1 == "default" { for (i = 1; i <= NF; i++) if ($i == "via" && (i + 1) <= NF) print $(i + 1) }'); do
        extra_v4="$extra_v4 $gw"
    done
    for sub in $(ip -4 route show scope link 2>/dev/null | awk 'index($1, "/") > 0 { print $1 }'); do
        extra_v4="$extra_v4 $sub"
    done
    for gw6 in $(ip -6 route show default 2>/dev/null | awk '$1 == "default" { for (i = 1; i <= NF; i++) if ($i == "via" && (i + 1) <= NF) print $(i + 1) }'); do
        case "$gw6" in
            *%*) ;;
            *) extra_v6="$extra_v6 $gw6" ;;
        esac
    done
fi

apply_nft() {
    action="$1"
    {
        printf 'table inet isolate_net {\n'
        printf '    chain output {\n'
        printf '        type filter hook output priority 0; policy accept;\n'
        printf '        oifname "lo" accept\n'
        for cidr in $BLOCK_V4 $extra_v4; do
            printf '        ip daddr %s %s\n' "$cidr" "$action"
        done
        for cidr in $BLOCK_V6 $extra_v6; do
            printf '        ip6 daddr %s %s\n' "$cidr" "$action"
        done
        printf '    }\n'
        printf '}\n'
    } | nft -f - 2>/dev/null
}

apply_iptables_v4() {
    ipt="$1"
    action="$2"
    "$ipt" -F OUTPUT 2>/dev/null || return 1
    "$ipt" -A OUTPUT -o lo -j ACCEPT 2>/dev/null || return 1
    for cidr in $BLOCK_V4 $extra_v4; do
        "$ipt" -A OUTPUT -d "$cidr" -j "$action" 2>/dev/null || return 1
    done
    return 0
}

apply_iptables_v6() {
    ipt6="$1"
    action="$2"
    "$ipt6" -F OUTPUT 2>/dev/null || return 1
    "$ipt6" -A OUTPUT -o lo -j ACCEPT 2>/dev/null || return 1
    for cidr in $BLOCK_V6 $extra_v6; do
        "$ipt6" -A OUTPUT -d "$cidr" -j "$action" 2>/dev/null || return 1
    done
    return 0
}

configured=0
if command -v nft >/dev/null 2>&1; then
    if apply_nft "reject"; then
        configured=1
    else
        nft delete table inet isolate_net 2>/dev/null || true
        if apply_nft "drop"; then
            configured=1
        fi
    fi
fi

if [ "$configured" -eq 0 ]; then
    v4_ok=0
    for ipt in iptables iptables-legacy; do
        if command -v "$ipt" >/dev/null 2>&1; then
            if apply_iptables_v4 "$ipt" REJECT || apply_iptables_v4 "$ipt" DROP; then
                v4_ok=1
                break
            fi
        fi
    done

    if [ "$v4_ok" -eq 0 ]; then
        echo "isolate-net-init: failed to apply IPv4 local-network firewall rules (nftables/iptables unavailable or lacking NET_ADMIN)" >&2
        exit 1
    fi

    if [ -s /proc/net/if_inet6 ]; then
        v6_ok=0
        for ipt6 in ip6tables ip6tables-legacy; do
            if command -v "$ipt6" >/dev/null 2>&1; then
                if apply_iptables_v6 "$ipt6" REJECT || apply_iptables_v6 "$ipt6" DROP; then
                    v6_ok=1
                    break
                fi
            fi
        done
        if [ "$v6_ok" -eq 0 ]; then
            echo "isolate-net-init: failed to apply IPv6 local-network firewall rules" >&2
            exit 1
        fi
    fi
fi

if [ -n "$extra_groups" ]; then
    exec setpriv --reuid="$target_uid" --regid="$target_gid" --groups="$target_gid,$extra_groups" --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs -- "$@"
else
    exec setpriv --reuid="$target_uid" --regid="$target_gid" --clear-groups --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs -- "$@"
fi
"#;

/// Node.js HTTP-over-Unix-socket inter-agent communication server baked into the `isolate` image.
///
/// Receives announcements and messages from agent containers over a shared Unix domain socket,
/// progressively persists all communications into a single JSON file (`comms.json` inside
/// `--log-dir`, or an explicit `--log-file`) using atomic temp-file + `fsync` + `rename` on every
/// accepted entry so an interrupted run preserves every message shared before termination, logs
/// every message to the console (`stdout`), and serves message/agent queries so agents can
/// communicate without direct filesystem access to the log directory.
pub const ISOLATE_COMMS_SERVER_SCRIPT: &str = r#"#!/usr/bin/env node
'use strict';

const fs = require('fs');
const http = require('http');
const path = require('path');

const MAX_BODY_BYTES = 1024 * 1024;
const AGENT_NAME_RE = /^[A-Za-z0-9._-]{1,64}$/;

let socketPath = '/run/isolate-comms/comms.sock';
let logDir = '/comms';
let logFile = null;

for (let i = 2; i < process.argv.length; i++) {
  const arg = process.argv[i];
  if (arg === '--socket' && i + 1 < process.argv.length) {
    socketPath = process.argv[++i];
  } else if (arg === '--log-dir' && i + 1 < process.argv.length) {
    logDir = process.argv[++i];
  } else if (arg === '--log-file' && i + 1 < process.argv.length) {
    logFile = process.argv[++i];
  } else {
    process.stderr.write(`isolate-comms-server: unexpected argument: ${arg}\n`);
    process.exit(1);
  }
}

const resolvedLogFile = logFile ? path.resolve(logFile) : path.join(logDir, 'comms.json');
const resolvedLogDir = path.dirname(resolvedLogFile);

function validAgentName(name) {
  return (
    typeof name === 'string' &&
    AGENT_NAME_RE.test(name) &&
    name !== '.' &&
    name !== '..'
  );
}

function validRecipient(to) {
  if (to === undefined || to === null || to === '' || to === 'all') {
    return true;
  }
  return validAgentName(to);
}

fs.mkdirSync(resolvedLogDir, { recursive: true });
fs.mkdirSync(path.dirname(socketPath), { recursive: true });
try {
  fs.unlinkSync(socketPath);
} catch (err) {
  if (err && err.code !== 'ENOENT') throw err;
}

const messages = [];
const agents = new Map();
let nextId = 1;
let writeSeq = 0;

function sortedAgents() {
  return Array.from(agents.values()).sort((a, b) => a.name.localeCompare(b.name));
}

function persistLogFile(updatedAt) {
  const payload = JSON.stringify(
    {
      updated_at: updatedAt || new Date().toISOString(),
      agents: sortedAgents(),
      messages,
    },
    null,
    2
  ) + '\n';
  const tmpPath = `${resolvedLogFile}.tmp.${process.pid}.${++writeSeq}`;
  let fd = null;
  try {
    fd = fs.openSync(tmpPath, 'w', 0o644);
    const buf = Buffer.from(payload, 'utf8');
    let offset = 0;
    while (offset < buf.length) {
      offset += fs.writeSync(fd, buf, offset, buf.length - offset);
    }
    fs.fsyncSync(fd);
    fs.closeSync(fd);
    fd = null;
    fs.renameSync(tmpPath, resolvedLogFile);
  } catch (err) {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch (_) {}
    }
    try {
      fs.unlinkSync(tmpPath);
    } catch (_) {}
    throw err;
  }
}

function loadExistingLogFile() {
  if (!fs.existsSync(resolvedLogFile)) {
    persistLogFile(new Date().toISOString());
    return;
  }
  try {
    const raw = fs.readFileSync(resolvedLogFile, 'utf8').trim();
    if (!raw) return;
    const parsed = JSON.parse(raw);
    const loadedMessages = Array.isArray(parsed)
      ? parsed
      : (parsed && Array.isArray(parsed.messages) ? parsed.messages : []);

    for (const item of loadedMessages) {
      if (!item || typeof item !== 'object' || typeof item.from !== 'string' || !item.from) {
        continue;
      }
      const parsedId = Number.parseInt(String(item.id ?? ''), 10);
      const id = Number.isFinite(parsedId) && parsedId > 0 ? parsedId : nextId;
      if (id >= nextId) nextId = id + 1;
      const record = {
        id,
        timestamp: typeof item.timestamp === 'string' ? item.timestamp : '',
        kind: typeof item.kind === 'string' ? item.kind : 'message',
        from: item.from,
        to: typeof item.to === 'string' && item.to ? item.to : 'all',
        reply_to: item.reply_to !== undefined && item.reply_to !== null ? String(item.reply_to) : null,
        body: typeof item.body === 'string' ? item.body : '',
      };
      messages.push(record);
      const prev = agents.get(record.from);
      agents.set(record.from, {
        name: record.from,
        last_seen: record.timestamp,
        status: record.kind === 'announce' ? record.body : (prev ? prev.status : ''),
      });
    }
  } catch (_) {
    // Ignore malformed pre-existing log file on startup and start fresh.
  }
}

loadExistingLogFile();

let stdoutErrorHandled = false;

function formatConsoleLog(record) {
  const reply = record.reply_to ? ` reply_to=${record.reply_to}` : '';
  const header = `[comms #${record.id} ${record.timestamp}] ${record.from} -> ${record.to} (${record.kind}${reply}):`;
  const normalized = record.body.replace(/\r\n/g, '\n');
  if (!normalized.includes('\n')) {
    return `${header} ${normalized}\n`;
  }
  const indented = normalized
    .split('\n')
    .map((line) => `  ${line}`)
    .join('\n');
  return `${header}\n${indented}\n`;
}

function logToConsole(record) {
  const line = formatConsoleLog(record);
  const buf = Buffer.from(line, 'utf8');
  let offset = 0;
  try {
    while (offset < buf.length) {
      const written = fs.writeSync(1, buf, offset, buf.length - offset);
      if (written <= 0) break;
      offset += written;
    }
  } catch (err) {
    if (err && (err.code === 'EAGAIN' || err.code === 'EWOULDBLOCK')) {
      try {
        if (!stdoutErrorHandled) {
          process.stdout.on('error', () => {});
          stdoutErrorHandled = true;
        }
        process.stdout.write(buf.subarray(offset));
      } catch (_) {}
    }
    // Ignore EPIPE or broken console streams so logging errors never block agent messaging.
  }
}

function writeLogEntry(kind, from, to, replyTo, body) {
  const timestamp = new Date().toISOString();
  const id = nextId++;

  const record = {
    id,
    timestamp,
    kind,
    from,
    to,
    reply_to: replyTo || null,
    body,
  };

  const prevAgent = agents.get(from);
  messages.push(record);
  agents.set(from, {
    name: from,
    last_seen: timestamp,
    status: kind === 'announce' ? body : (prevAgent ? prevAgent.status : ''),
  });

  try {
    persistLogFile(timestamp);
  } catch (err) {
    messages.pop();
    if (prevAgent) agents.set(from, prevAgent);
    else agents.delete(from);
    nextId--;
    throw err;
  }

  logToConsole(record);
  return record;
}

function sendJson(res, status, obj) {
  const payload = JSON.stringify(obj);
  res.writeHead(status, {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(payload),
  });
  res.end(payload);
}

function readJsonBody(req, callback) {
  const chunks = [];
  let total = 0;
  let aborted = false;
  req.on('data', (chunk) => {
    if (aborted) return;
    total += chunk.length;
    if (total > MAX_BODY_BYTES) {
      aborted = true;
      callback(new Error('payload too large'));
      return;
    }
    chunks.push(chunk);
  });
  req.on('end', () => {
    if (aborted) return;
    const raw = Buffer.concat(chunks).toString('utf8').trim();
    if (!raw) {
      callback(null, {});
      return;
    }
    try {
      callback(null, JSON.parse(raw));
    } catch (_) {
      callback(new Error('invalid JSON body'));
    }
  });
  req.on('error', (err) => {
    if (!aborted) {
      aborted = true;
      callback(err);
    }
  });
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url || '/', 'http://localhost');

  if (req.method === 'GET' && url.pathname === '/health') {
    return sendJson(res, 200, { ok: true });
  }

  if (req.method === 'GET' && url.pathname === '/agents') {
    return sendJson(res, 200, { agents: sortedAgents() });
  }

  if (req.method === 'GET' && url.pathname === '/messages') {
    const sinceRaw = url.searchParams.get('since');
    const fromFilter = url.searchParams.get('from');
    const toFilter = url.searchParams.get('to');
    const sinceId = sinceRaw ? Number.parseInt(sinceRaw, 10) : 0;

    const filtered = messages.filter((m) => {
      if (Number.isFinite(sinceId) && sinceId > 0 && m.id <= sinceId) return false;
      if (fromFilter && m.from !== fromFilter) return false;
      if (toFilter && m.to !== toFilter && m.to !== 'all') return false;
      return true;
    });
    return sendJson(res, 200, { messages: filtered });
  }

  if (req.method === 'POST' && (url.pathname === '/announce' || url.pathname === '/messages')) {
    return readJsonBody(req, (err, payload) => {
      if (err) {
        return sendJson(res, 400, { error: err.message });
      }
      const from = typeof payload.from === 'string' ? payload.from.trim() : '';
      if (!validAgentName(from)) {
        return sendJson(res, 400, { error: 'invalid or missing "from" agent name' });
      }

      if (url.pathname === '/announce') {
        const status = typeof payload.status === 'string' && payload.status.trim()
          ? payload.status.trim()
          : 'online';
        try {
          const record = writeLogEntry('announce', from, 'all', null, status);
          return sendJson(res, 201, record);
        } catch (writeErr) {
          return sendJson(res, 500, { error: `failed to log announcement: ${writeErr.message}` });
        }
      }

      const to = typeof payload.to === 'string' && payload.to.trim() ? payload.to.trim() : 'all';
      if (!validRecipient(to)) {
        return sendJson(res, 400, { error: 'invalid "to" recipient name' });
      }
      const body = typeof payload.body === 'string' ? payload.body.trim() : '';
      if (!body) {
        return sendJson(res, 400, { error: 'message "body" cannot be empty' });
      }
      const replyTo = typeof payload.reply_to === 'string' && payload.reply_to.trim()
        ? payload.reply_to.trim().replace(/[\r\n]/g, '')
        : null;

      try {
        const record = writeLogEntry('message', from, to, replyTo, body);
        return sendJson(res, 201, record);
      } catch (writeErr) {
        return sendJson(res, 500, { error: `failed to log message: ${writeErr.message}` });
      }
    });
  }

  sendJson(res, 404, { error: 'not found' });
});

function shutdown() {
  server.close(() => {
    try {
      fs.unlinkSync(socketPath);
    } catch (_) {}
    process.exit(0);
  });
  setTimeout(() => process.exit(0), 1000).unref();
}

process.on('SIGTERM', shutdown);
process.on('SIGINT', shutdown);

server.listen(socketPath, () => {
  try {
    fs.chmodSync(socketPath, 0o660);
  } catch (_) {}
});
"#;

/// Node.js CLI helper (`/usr/local/bin/comms`) baked into the `isolate` image for agents to talk
/// to the container communication server over `$ISOLATE_COMMS_SOCKET`.
pub const ISOLATE_COMMS_CLI_SCRIPT: &str = r#"#!/usr/bin/env node
'use strict';

const fs = require('fs');
const http = require('http');

const socketPath = process.env.ISOLATE_COMMS_SOCKET || '/run/isolate-comms/comms.sock';
const defaultAgent = process.env.ISOLATE_AGENT_NAME || '';

function usage() {
  process.stderr.write(
    'Usage:\n' +
    '  comms announce [--from <name>] [message...]\n' +
    '  comms send [--from <name>] [--to <agent>] [--reply-to <id>] <message...>\n' +
    '  comms list [--since <id>] [--from <agent>] [--to <agent>] [--json]\n' +
    '  comms who [--json]\n' +
    '  comms health\n'
  );
  process.exit(2);
}

function request(method, reqPath, bodyObj) {
  return new Promise((resolve, reject) => {
    const payload = bodyObj !== undefined ? JSON.stringify(bodyObj) : null;
    const headers = {};
    if (payload !== null) {
      headers['Content-Type'] = 'application/json';
      headers['Content-Length'] = Buffer.byteLength(payload);
    }
    const req = http.request({ socketPath, path: reqPath, method, headers }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => {
        const raw = Buffer.concat(chunks).toString('utf8');
        let parsed = null;
        try {
          parsed = raw ? JSON.parse(raw) : {};
        } catch (_) {
          parsed = { raw };
        }
        resolve({ status: res.statusCode || 0, body: parsed });
      });
    });
    req.on('error', reject);
    if (payload !== null) req.write(payload);
    req.end();
  });
}

async function main() {
  const args = process.argv.slice(2);
  const sub = args[0];
  if (!sub || sub === '-h' || sub === '--help') usage();

  if (sub === 'health') {
    const res = await request('GET', '/health');
    if (res.status !== 200) {
      process.stderr.write(`comms: unhealthy (${res.status})\n`);
      process.exit(1);
    }
    process.stdout.write('ok\n');
    return;
  }

  if (sub === 'who') {
    const asJson = args.includes('--json');
    const res = await request('GET', '/agents');
    if (res.status !== 200) {
      process.stderr.write(`comms: error (${res.status}): ${JSON.stringify(res.body)}\n`);
      process.exit(1);
    }
    if (asJson) {
      process.stdout.write(`${JSON.stringify(res.body, null, 2)}\n`);
      return;
    }
    const list = res.body.agents || [];
    if (list.length === 0) {
      process.stdout.write('(no agents have announced yet)\n');
      return;
    }
    for (const a of list) {
      const status = a.status ? ` - ${a.status}` : '';
      process.stdout.write(`${a.name} (last seen ${a.last_seen})${status}\n`);
    }
    return;
  }

  if (sub === 'list') {
    const params = new URLSearchParams();
    let asJson = false;
    for (let i = 1; i < args.length; i++) {
      if (args[i] === '--since' && i + 1 < args.length) params.set('since', args[++i]);
      else if (args[i] === '--from' && i + 1 < args.length) params.set('from', args[++i]);
      else if (args[i] === '--to' && i + 1 < args.length) params.set('to', args[++i]);
      else if (args[i] === '--json') asJson = true;
      else usage();
    }
    const qs = params.toString();
    const res = await request('GET', qs ? `/messages?${qs}` : '/messages');
    if (res.status !== 200) {
      process.stderr.write(`comms: error (${res.status}): ${JSON.stringify(res.body)}\n`);
      process.exit(1);
    }
    if (asJson) {
      process.stdout.write(`${JSON.stringify(res.body, null, 2)}\n`);
      return;
    }
    const list = res.body.messages || [];
    if (list.length === 0) {
      process.stdout.write('(no messages)\n');
      return;
    }
    for (const m of list) {
      const reply = m.reply_to ? ` reply_to=${m.reply_to}` : '';
      process.stdout.write(`[#${m.id} ${m.timestamp}] ${m.from} -> ${m.to} (${m.kind}${reply}):\n${m.body}\n\n`);
    }
    return;
  }

  if (sub === 'announce') {
    let from = defaultAgent;
    const text = [];
    for (let i = 1; i < args.length; i++) {
      if (args[i] === '--from' && i + 1 < args.length) from = args[++i];
      else text.push(args[i]);
    }
    if (!from) {
      process.stderr.write('comms: agent name not set (set ISOLATE_AGENT_NAME or pass --from)\n');
      process.exit(1);
    }
    const res = await request('POST', '/announce', { from, status: text.join(' ') });
    if (res.status !== 201) {
      process.stderr.write(`comms: announce failed (${res.status}): ${res.body.error || JSON.stringify(res.body)}\n`);
      process.exit(1);
    }
    process.stdout.write(`Logged announce #${res.body.id} (${res.body.from})\n`);
    return;
  }

  if (sub === 'send') {
    let from = defaultAgent;
    let to = 'all';
    let replyTo = null;
    const text = [];
    for (let i = 1; i < args.length; i++) {
      if (args[i] === '--from' && i + 1 < args.length) from = args[++i];
      else if (args[i] === '--to' && i + 1 < args.length) to = args[++i];
      else if (args[i] === '--reply-to' && i + 1 < args.length) replyTo = args[++i];
      else text.push(args[i]);
    }
    if (!from) {
      process.stderr.write('comms: agent name not set (set ISOLATE_AGENT_NAME or pass --from)\n');
      process.exit(1);
    }
    let body = text.join(' ');
    if (!body || body === '-') {
      body = fs.readFileSync(0, 'utf8').trim();
    }
    if (!body) {
      process.stderr.write('comms: message body cannot be empty\n');
      process.exit(1);
    }
    const res = await request('POST', '/messages', { from, to, reply_to: replyTo, body });
    if (res.status !== 201) {
      process.stderr.write(`comms: send failed (${res.status}): ${res.body.error || JSON.stringify(res.body)}\n`);
      process.exit(1);
    }
    process.stdout.write(`Sent message #${res.body.id} (${res.body.from} -> ${res.body.to})\n`);
    return;
  }

  usage();
}

main().catch((err) => {
  process.stderr.write(`comms: connection failed (${socketPath}): ${err.message}\n`);
  process.exit(1);
});
"#;

/// POSIX shell wrapper (`/usr/local/bin/chromium`, symlinked to `google-chrome`, `chrome`, and
/// `chromium-browser`) baked into the `isolate` image so agents and test runners can invoke
/// Playwright's captive Chromium cleanly inside `--cap-drop=ALL --security-opt=no-new-privileges`.
pub const ISOLATE_CHROME_WRAPPER_SCRIPT: &str = r#"#!/bin/sh
set -eu

browsers_dir="${PLAYWRIGHT_BROWSERS_PATH:-/usr/local/share/ms-playwright}"
chrome_bin=""

if command -v node >/dev/null 2>&1; then
    chrome_bin="$(NODE_PATH="${NODE_PATH:-/usr/local/lib/node_modules}" node -e "try { const p = require('playwright').chromium.executablePath(); if (p) process.stdout.write(p); } catch (_) {}" 2>/dev/null || true)"
fi

if [ -z "$chrome_bin" ] || [ ! -x "$chrome_bin" ]; then
    for candidate in \
        "$browsers_dir"/chromium-*/chrome-linux*/chrome \
        "$browsers_dir"/chromium_headless_shell-*/chrome-linux*/headless_shell \
        "$browsers_dir"/chromium_headless_shell-*/chrome-linux*/chrome-headless-shell; do
        if [ -x "$candidate" ]; then
            chrome_bin="$candidate"
            break
        fi
    done
fi

if [ -z "$chrome_bin" ] || [ ! -x "$chrome_bin" ]; then
    echo "isolate chromium wrapper: captive Chromium binary not found under '$browsers_dir'" >&2
    exit 127
fi

exec "$chrome_bin" \
    --no-sandbox \
    --disable-setuid-sandbox \
    --disable-dev-shm-usage \
    --disable-gpu \
    "$@"
"#;

/// Node.js visual web-application verification CLI (`/usr/local/bin/webcheck`) baked into the
/// `isolate` image. Powered by Playwright + captive Chromium (plus ImageMagick for visual diffs).
pub const ISOLATE_WEBCHECK_CLI_SCRIPT: &str = r#"#!/usr/bin/env node
'use strict';

const fs = require('fs');
const http = require('http');
const https = require('https');
const path = require('path');
const { spawn, spawnSync } = require('child_process');

const MIME_TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.htm': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.cjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.webp': 'image/webp',
  '.gif': 'image/gif',
  '.ico': 'image/x-icon',
  '.woff': 'font/woff',
  '.woff2': 'font/woff2',
  '.ttf': 'font/ttf',
  '.otf': 'font/otf',
  '.wasm': 'application/wasm',
  '.txt': 'text/plain; charset=utf-8',
  '.xml': 'application/xml; charset=utf-8',
  '.map': 'application/json; charset=utf-8',
};

function usage(exitCode) {
  process.stderr.write(
    'Usage:\n' +
    '  webcheck capture [url] [options]\n' +
    '  webcheck diff <before.png> <after.png> [--out <diff.png>] [--fuzz <pct>] [--json]\n' +
    '  webcheck doctor [--json]\n\n' +
    'Capture options:\n' +
    '  -o, --out <path>              Screenshot PNG path (default: /tmp/webcheck.png)\n' +
    '  --viewport <WxH>              Viewport size, repeatable or comma-separated (default: 1280x800)\n' +
    '  --full-page / --no-full-page  Capture full scrollable page (default: true)\n' +
    '  --wait-until <event>          load | domcontentloaded | networkidle (default: networkidle)\n' +
    '  --wait-for <selector>         Wait for CSS selector to become visible before capture\n' +
    '  --wait-ms <ms>                Extra settle delay in ms after load (default: 0)\n' +
    '  --click <selector>            Click element before capture (repeatable)\n' +
    '  --fill <selector>=<value>     Fill form input before capture (repeatable)\n' +
    '  --color-scheme <light|dark>   Emulate prefers-color-scheme\n' +
    '  --device-scale-factor <N>     Device pixel ratio (default: 1)\n' +
    '  --timeout <ms>                Navigation & action timeout in ms (default: 30000)\n' +
    '  --serve <cmd>                 Start a local dev server, wait for URL, and stop it after capture\n' +
    '  --serve-timeout <ms>          Max time to wait for --serve URL readiness (default: 30000)\n' +
    '  --serve-dir <dir>             Serve a static directory on an ephemeral 127.0.0.1 port\n' +
    '  --dump-dom <path>             Write rendered HTML DOM to file\n' +
    '  --dump-text                   Include visible text preview in output\n' +
    '  --fail-on-error               Exit non-zero on console/page/HTTP/broken-image errors\n' +
    '  --json                        Output structured JSON report\n'
  );
  process.exit(exitCode);
}

function loadPlaywright() {
  const candidates = [
    'playwright',
    '/usr/local/lib/node_modules/playwright',
    '/usr/lib/node_modules/playwright',
  ];
  for (const mod of candidates) {
    try {
      return require(mod);
    } catch (_) {}
  }
  throw new Error(
    'playwright module not found (ensure NODE_PATH=/usr/local/lib/node_modules or run `ai rebuild`)'
  );
}

function parseViewportSpec(raw) {
  const parts = String(raw || '').split(',').map((s) => s.trim()).filter(Boolean);
  const out = [];
  for (const p of parts) {
    const m = /^(\d+)x(\d+)$/i.exec(p);
    if (!m) {
      throw new Error(`invalid --viewport '${p}' (expected WxH, e.g. 1280x800)`);
    }
    const width = Number.parseInt(m[1], 10);
    const height = Number.parseInt(m[2], 10);
    if (width <= 0 || height <= 0) {
      throw new Error(`viewport dimensions must be positive: '${p}'`);
    }
    out.push({ width, height, label: `${width}x${height}` });
  }
  return out;
}

function screenshotPathForViewport(basePath, vp, totalViewports) {
  if (totalViewports <= 1) return basePath;
  const parsed = path.parse(basePath);
  const ext = parsed.ext || '.png';
  return path.join(parsed.dir, `${parsed.name}-${vp.label}${ext}`);
}

function startStaticServer(rootDir) {
  const resolvedRoot = path.resolve(rootDir);
  if (!fs.existsSync(resolvedRoot) || !fs.statSync(resolvedRoot).isDirectory()) {
    throw new Error(`--serve-dir '${rootDir}' does not exist or is not a directory`);
  }

  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      try {
        const reqUrl = new URL(req.url || '/', 'http://127.0.0.1');
        let rel = decodeURIComponent(reqUrl.pathname).replace(/^\/+/, '');
        let target = path.resolve(resolvedRoot, rel);
        if (target !== resolvedRoot && !target.startsWith(resolvedRoot + path.sep)) {
          res.writeHead(403, { 'Content-Type': 'text/plain' });
          res.end('Forbidden');
          return;
        }
        if (fs.existsSync(target) && fs.statSync(target).isDirectory()) {
          target = path.join(target, 'index.html');
        }
        if (!fs.existsSync(target) || !fs.statSync(target).isFile()) {
          res.writeHead(404, { 'Content-Type': 'text/plain' });
          res.end('Not Found');
          return;
        }
        const ext = path.extname(target).toLowerCase();
        const contentType = MIME_TYPES[ext] || 'application/octet-stream';
        const data = fs.readFileSync(target);
        res.writeHead(200, {
          'Content-Type': contentType,
          'Content-Length': data.length,
        });
        res.end(data);
      } catch (err) {
        res.writeHead(500, { 'Content-Type': 'text/plain' });
        res.end(String(err.message || err));
      }
    });
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve({
        baseUrl: `http://127.0.0.1:${addr.port}`,
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

function probeHttpUrl(targetUrl, timeoutMs) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (ok) => {
      if (!settled) {
        settled = true;
        resolve(ok);
      }
    };
    try {
      const u = new URL(targetUrl);
      const client = u.protocol === 'https:' ? https : http;
      const req = client.request(
        {
          hostname: u.hostname,
          port: u.port || (u.protocol === 'https:' ? 443 : 80),
          path: (u.pathname || '/') + (u.search || ''),
          method: 'GET',
          rejectUnauthorized: false,
          timeout: timeoutMs,
        },
        (res) => {
          res.resume();
          finish((res.statusCode || 0) > 0 && (res.statusCode || 500) < 500);
        }
      );
      req.on('error', () => finish(false));
      req.on('timeout', () => {
        req.destroy();
        finish(false);
      });
      req.end();
    } catch (_) {
      finish(false);
    }
  });
}

async function startManagedServer(cmd, targetUrl, timeoutMs) {
  const child = spawn('/bin/sh', ['-c', cmd], {
    stdio: ['ignore', 'pipe', 'pipe'],
    detached: true,
  });
  let stderrTail = '';
  let exited = false;
  let exitCode = null;
  child.stderr.on('data', (chunk) => {
    stderrTail = (stderrTail + chunk.toString('utf8')).slice(-2048);
  });
  child.stdout.on('data', () => {});
  child.on('exit', (code) => {
    exited = true;
    exitCode = code;
  });

  const stop = () => {
    if (!exited && child.pid) {
      try {
        process.kill(-child.pid, 'SIGTERM');
      } catch (_) {
        try {
          child.kill('SIGTERM');
        } catch (_) {}
      }
      setTimeout(() => {
        if (!exited && child.pid) {
          try {
            process.kill(-child.pid, 'SIGKILL');
          } catch (_) {
            try {
              child.kill('SIGKILL');
            } catch (_) {}
          }
        }
      }, 1500).unref();
    }
  };

  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (exited) {
      stop();
      throw new Error(
        `--serve command exited early (code ${exitCode}) before '${targetUrl}' became ready` +
        (stderrTail.trim() ? `:\n${stderrTail.trim()}` : '')
      );
    }
    if (await probeHttpUrl(targetUrl, 1000)) {
      return { stop };
    }
    await new Promise((r) => setTimeout(r, 200));
  }

  stop();
  throw new Error(
    `timed out after ${timeoutMs}ms waiting for --serve URL '${targetUrl}' to respond` +
    (stderrTail.trim() ? `:\n${stderrTail.trim()}` : '')
  );
}

async function runCapture(args) {
  let targetUrl = null;
  let outPath = '/tmp/webcheck.png';
  let viewports = [];
  let fullPage = true;
  let waitUntil = 'networkidle';
  let waitFor = null;
  let waitMs = 0;
  const clicks = [];
  const fills = [];
  let colorScheme = null;
  let deviceScaleFactor = 1;
  let timeoutMs = 30000;
  let serveCmd = null;
  let serveTimeoutMs = 30000;
  let serveDir = null;
  let dumpDomPath = null;
  let dumpText = false;
  let failOnError = false;
  let asJson = false;

  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if ((a === '-o' || a === '--out') && i + 1 < args.length) outPath = args[++i];
    else if (a === '--viewport' && i + 1 < args.length) viewports.push(...parseViewportSpec(args[++i]));
    else if (a === '--full-page') fullPage = true;
    else if (a === '--no-full-page') fullPage = false;
    else if (a === '--wait-until' && i + 1 < args.length) waitUntil = args[++i];
    else if (a === '--wait-for' && i + 1 < args.length) waitFor = args[++i];
    else if (a === '--wait-ms' && i + 1 < args.length) waitMs = Number.parseInt(args[++i], 10);
    else if (a === '--click' && i + 1 < args.length) clicks.push(args[++i]);
    else if (a === '--fill' && i + 1 < args.length) {
      const raw = args[++i];
      const eq = raw.indexOf('=');
      if (eq <= 0) throw new Error(`invalid --fill '${raw}' (expected selector=value)`);
      fills.push({ selector: raw.slice(0, eq), value: raw.slice(eq + 1) });
    }
    else if (a === '--color-scheme' && i + 1 < args.length) colorScheme = args[++i];
    else if (a === '--device-scale-factor' && i + 1 < args.length) {
      deviceScaleFactor = Number.parseFloat(args[++i]);
    }
    else if (a === '--timeout' && i + 1 < args.length) timeoutMs = Number.parseInt(args[++i], 10);
    else if (a === '--serve' && i + 1 < args.length) serveCmd = args[++i];
    else if (a === '--serve-timeout' && i + 1 < args.length) {
      serveTimeoutMs = Number.parseInt(args[++i], 10);
    }
    else if (a === '--serve-dir' && i + 1 < args.length) serveDir = args[++i];
    else if (a === '--dump-dom' && i + 1 < args.length) dumpDomPath = args[++i];
    else if (a === '--dump-text') dumpText = true;
    else if (a === '--fail-on-error') failOnError = true;
    else if (a === '--json') asJson = true;
    else if (!a.startsWith('-') && targetUrl === null) targetUrl = a;
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }

  if (viewports.length === 0) {
    viewports = [{ width: 1280, height: 800, label: '1280x800' }];
  }
  if (!['load', 'domcontentloaded', 'networkidle', 'commit'].includes(waitUntil)) {
    throw new Error(`invalid --wait-until '${waitUntil}'`);
  }
  if (colorScheme && !['light', 'dark', 'no-preference'].includes(colorScheme)) {
    throw new Error(`invalid --color-scheme '${colorScheme}' (expected light or dark)`);
  }
  if (serveCmd && serveDir) {
    throw new Error('--serve and --serve-dir cannot be combined');
  }
  if (!targetUrl && !serveDir) {
    throw new Error('missing target URL (or pass --serve-dir <dir>)');
  }

  let staticSrv = null;
  let managedSrv = null;
  let browser = null;

  try {
    let resolvedUrl = targetUrl || '/';
    if (serveDir) {
      staticSrv = await startStaticServer(serveDir);
      if (/^https?:\/\//i.test(resolvedUrl)) {
        // Explicit URL provided alongside --serve-dir; honor it.
      } else {
        const suffix = resolvedUrl.startsWith('/') ? resolvedUrl : `/${resolvedUrl}`;
        resolvedUrl = `${staticSrv.baseUrl}${suffix}`;
      }
    } else if (serveCmd) {
      managedSrv = await startManagedServer(serveCmd, resolvedUrl, serveTimeoutMs);
    }

    const { chromium } = loadPlaywright();
    browser = await chromium.launch({
      headless: true,
      args: [
        '--no-sandbox',
        '--disable-setuid-sandbox',
        '--disable-dev-shm-usage',
        '--disable-gpu',
      ],
    });

    const captures = [];
    for (let idx = 0; idx < viewports.length; idx++) {
      const vp = viewports[idx];
      const context = await browser.newContext({
        viewport: { width: vp.width, height: vp.height },
        deviceScaleFactor,
        colorScheme: colorScheme || undefined,
      });
      const page = await context.newPage();
      page.setDefaultTimeout(timeoutMs);

      const consoleErrors = [];
      const consoleWarnings = [];
      const pageErrors = [];
      const failedRequests = [];

      page.on('console', (msg) => {
        const type = msg.type();
        if (type === 'error') consoleErrors.push(msg.text());
        else if (type === 'warning') consoleWarnings.push(msg.text());
      });
      page.on('pageerror', (err) => {
        pageErrors.push(String(err && err.stack ? err.stack : err));
      });
      page.on('requestfailed', (req) => {
        const failure = req.failure();
        failedRequests.push({
          url: req.url(),
          method: req.method(),
          error: failure ? failure.errorText : 'request failed',
        });
      });
      page.on('response', (res) => {
        if (res.status() >= 400) {
          failedRequests.push({
            url: res.url(),
            method: res.request().method(),
            status: res.status(),
          });
        }
      });

      const response = await page.goto(resolvedUrl, { waitUntil, timeout: timeoutMs });
      if (waitFor) {
        await page.waitForSelector(waitFor, { state: 'visible', timeout: timeoutMs });
      }
      for (const f of fills) {
        await page.fill(f.selector, f.value, { timeout: timeoutMs });
      }
      for (const sel of clicks) {
        await page.click(sel, { timeout: timeoutMs });
      }
      if (waitMs > 0) {
        await page.waitForTimeout(waitMs);
      }

      const shotPath = screenshotPathForViewport(outPath, vp, viewports.length);
      fs.mkdirSync(path.dirname(path.resolve(shotPath)), { recursive: true });
      await page.screenshot({ path: shotPath, fullPage });

      if (dumpDomPath && idx === 0) {
        fs.mkdirSync(path.dirname(path.resolve(dumpDomPath)), { recursive: true });
        fs.writeFileSync(dumpDomPath, await page.content(), 'utf8');
      }

      const metrics = await page.evaluate(() => {
        const docEl = document.documentElement;
        const body = document.body;
        const imgs = Array.from(document.querySelectorAll('img'));
        const brokenImages = imgs
          .filter((img) => !img.complete || img.naturalWidth === 0)
          .map((img) => img.getAttribute('src') || img.currentSrc || '(no src)');
        const textPreview = body ? (body.innerText || '').trim().slice(0, 2000) : '';
        return {
          title: document.title || '',
          innerWidth: window.innerWidth,
          innerHeight: window.innerHeight,
          scrollWidth: docEl ? docEl.scrollWidth : 0,
          scrollHeight: docEl ? docEl.scrollHeight : 0,
          horizontalOverflow: docEl ? docEl.scrollWidth > window.innerWidth : false,
          imageCount: imgs.length,
          brokenImages,
          textPreview,
        };
      });

      captures.push({
        viewport: vp.label,
        url: page.url(),
        status: response ? response.status() : null,
        title: metrics.title,
        screenshot: path.resolve(shotPath),
        fullPage,
        dimensions: {
          innerWidth: metrics.innerWidth,
          innerHeight: metrics.innerHeight,
          scrollWidth: metrics.scrollWidth,
          scrollHeight: metrics.scrollHeight,
        },
        horizontalOverflow: metrics.horizontalOverflow,
        imageCount: metrics.imageCount,
        brokenImages: metrics.brokenImages,
        consoleErrors,
        consoleWarnings,
        pageErrors,
        failedRequests,
        ...(dumpText ? { textPreview: metrics.textPreview } : {}),
      });

      await context.close();
    }

    const totalErrors = captures.reduce(
      (acc, c) =>
        acc +
        c.consoleErrors.length +
        c.pageErrors.length +
        c.failedRequests.length +
        c.brokenImages.length,
      0
    );
    const report = {
      ok: totalErrors === 0,
      url: resolvedUrl,
      ...(dumpDomPath ? { domPath: path.resolve(dumpDomPath) } : {}),
      captures,
    };

    if (asJson) {
      process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    } else {
      for (const c of captures) {
        process.stdout.write(
          `Captured [${c.viewport}] ${c.url} (status=${c.status ?? 'n/a'}, title=${JSON.stringify(c.title)})\n` +
          `  screenshot: ${c.screenshot}\n` +
          `  layout: ${c.dimensions.scrollWidth}x${c.dimensions.scrollHeight}` +
          (c.horizontalOverflow ? ' [WARNING: horizontal overflow detected]' : '') + '\n' +
          `  errors: console=${c.consoleErrors.length}, page=${c.pageErrors.length}, network=${c.failedRequests.length}, broken_images=${c.brokenImages.length}\n`
        );
        for (const e of c.consoleErrors) process.stdout.write(`    console.error: ${e}\n`);
        for (const e of c.pageErrors) process.stdout.write(`    pageerror: ${e}\n`);
        for (const r of c.failedRequests) {
          process.stdout.write(`    failed request: ${r.method} ${r.url} (${r.status || r.error})\n`);
        }
        for (const src of c.brokenImages) {
          process.stdout.write(`    broken image: ${src}\n`);
        }
        if (dumpText && c.textPreview) {
          process.stdout.write(`  text:\n${c.textPreview}\n`);
        }
      }
    }

    if (failOnError && totalErrors > 0) {
      process.exitCode = 1;
    }
  } finally {
    if (browser) {
      try {
        await browser.close();
      } catch (_) {}
    }
    if (managedSrv) managedSrv.stop();
    if (staticSrv) await staticSrv.close();
  }
}

function runDiff(args) {
  const positional = [];
  let outPath = '/tmp/webcheck-diff.png';
  let fuzz = null;
  let asJson = false;

  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if ((a === '-o' || a === '--out') && i + 1 < args.length) outPath = args[++i];
    else if (a === '--fuzz' && i + 1 < args.length) fuzz = args[++i];
    else if (a === '--json') asJson = true;
    else if (!a.startsWith('-')) positional.push(a);
    else throw new Error(`unknown option: '${a}'`);
  }

  if (positional.length !== 2) {
    throw new Error('diff requires exactly two image paths: webcheck diff <before.png> <after.png>');
  }
  const [beforeImg, afterImg] = positional;
  for (const img of [beforeImg, afterImg]) {
    if (!fs.existsSync(img)) {
      throw new Error(`image not found: '${img}'`);
    }
  }

  fs.mkdirSync(path.dirname(path.resolve(outPath)), { recursive: true });
  const ident = (p) => {
    const r = spawnSync('identify', ['-format', '%w %h', p], { encoding: 'utf8' });
    if (r.status !== 0) return null;
    const parts = r.stdout.trim().split(/\s+/).map((n) => Number.parseInt(n, 10));
    return parts.length === 2 && parts.every(Number.isFinite) ? { width: parts[0], height: parts[1] } : null;
  };
  const beforeDim = ident(beforeImg);
  const afterDim = ident(afterImg);

  const cmpArgs = ['-metric', 'AE'];
  if (fuzz) cmpArgs.push('-fuzz', fuzz);
  cmpArgs.push(beforeImg, afterImg, outPath);
  const cmp = spawnSync('compare', cmpArgs, { encoding: 'utf8' });
  if (cmp.error) {
    throw new Error(`failed to execute ImageMagick 'compare': ${cmp.error.message}`);
  }
  if (cmp.status !== 0 && cmp.status !== 1) {
    throw new Error(`ImageMagick compare failed (exit ${cmp.status}): ${(cmp.stderr || '').trim()}`);
  }

  const metricText = (cmp.stderr || cmp.stdout || '').trim().split(/\s+/)[0] || '0';
  const diffPixels = Number.parseFloat(metricText);
  const totalPixels = beforeDim ? beforeDim.width * beforeDim.height : null;
  const diffPercent = totalPixels && Number.isFinite(diffPixels)
    ? Number(((diffPixels / totalPixels) * 100).toFixed(4))
    : null;

  const result = {
    identical: cmp.status === 0 && diffPixels === 0,
    before: path.resolve(beforeImg),
    after: path.resolve(afterImg),
    diffImage: path.resolve(outPath),
    beforeDimensions: beforeDim,
    afterDimensions: afterDim,
    diffPixels: Number.isFinite(diffPixels) ? diffPixels : null,
    diffPercent,
  };

  if (asJson) {
    process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
  } else {
    const pct = diffPercent !== null ? ` (${diffPercent}%)` : '';
    process.stdout.write(
      `Diff: ${result.identical ? 'IDENTICAL' : `${result.diffPixels} differing pixels${pct}`}\n` +
      `  diff image: ${result.diffImage}\n`
    );
  }
}

function runDoctor(args) {
  const asJson = args.includes('--json');
  let playwrightOk = false;
  let chromiumExecutable = null;
  let playwrightError = null;
  try {
    const pw = loadPlaywright();
    chromiumExecutable = pw.chromium.executablePath();
    playwrightOk = Boolean(chromiumExecutable && fs.existsSync(chromiumExecutable));
  } catch (err) {
    playwrightError = String(err.message || err);
  }

  const hasBin = (name) => {
    const r = spawnSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' });
    return r.status === 0 ? r.stdout.trim() : null;
  };

  const info = {
    ok: playwrightOk,
    playwright: playwrightOk,
    playwrightBrowsersPath: process.env.PLAYWRIGHT_BROWSERS_PATH || null,
    chromiumExecutable,
    chromiumWrapper: hasBin('chromium'),
    googleChromeWrapper: hasBin('google-chrome'),
    imagemagickCompare: hasBin('compare'),
    imagemagickIdentify: hasBin('identify'),
    xvfbRun: hasBin('xvfb-run'),
    jq: hasBin('jq'),
    ...(playwrightError ? { error: playwrightError } : {}),
  };

  if (asJson) {
    process.stdout.write(`${JSON.stringify(info, null, 2)}\n`);
  } else {
    process.stdout.write(
      `webcheck doctor: ${info.ok ? 'OK' : 'NOT READY'}\n` +
      `  playwright chromium: ${info.chromiumExecutable || info.error || 'missing'}\n` +
      `  chromium wrapper:    ${info.chromiumWrapper || 'missing'}\n` +
      `  imagemagick compare: ${info.imagemagickCompare || 'missing'}\n` +
      `  xvfb-run:            ${info.xvfbRun || 'missing'}\n` +
      `  jq:                  ${info.jq || 'missing'}\n`
    );
  }
  if (!info.ok) process.exitCode = 1;
}

async function main() {
  const args = process.argv.slice(2);
  const sub = args[0];
  if (!sub || sub === '-h' || sub === '--help') usage(0);
  if (sub === 'capture') {
    await runCapture(args.slice(1));
    return;
  }
  if (sub === 'diff') {
    runDiff(args.slice(1));
    return;
  }
  if (sub === 'doctor') {
    runDoctor(args.slice(1));
    return;
  }
  // Allow shorthand: `webcheck <url> [options]`
  if (/^https?:\/\//i.test(sub) || sub.startsWith('file://')) {
    await runCapture(args);
    return;
  }
  throw new Error(`unknown subcommand '${sub}' (expected capture, diff, or doctor)`);
}

main().catch((err) => {
  process.stderr.write(`webcheck: ${err.message || err}\n`);
  process.exit(1);
});
"#;

/// Node.js Android emulator management and app observation CLI (`/usr/local/bin/android-emu`)
/// baked into the `isolate` image so agents can boot, interact with, screenshot, inspect UI
/// hierarchies, read logcat, and test Android apps cleanly inside isolated containers.
pub const ISOLATE_ANDROID_EMU_CLI_SCRIPT: &str = r#"#!/usr/bin/env node
'use strict';

const fs = require('fs');
const path = require('path');
const { spawn, spawnSync } = require('child_process');

const DEFAULT_AVD = process.env.ANDROID_DEFAULT_AVD || 'isolate_pixel';
const DEFAULT_TEMPLATE_DIR = process.env.ANDROID_AVD_TEMPLATE_DIR || '/usr/local/share/android-avd';
const DEFAULT_AVD_HOME = process.env.ANDROID_AVD_HOME || '/tmp/android-avd';

function usage(exitCode) {
  process.stderr.write(
    'Usage:\n' +
    '  android-emu start [--avd <name>] [--port <5554>] [--timeout <secs>] [--gpu <mode>] [--no-accel] [--wipe-data] [--avd-home <dir>]\n' +
    '  android-emu stop [--serial <emulator-5554>] [--port <5554>]\n' +
    '  android-emu install <apk-path> [--launch <pkg|pkg/activity>] [--grant-permissions] [--serial <serial>]\n' +
    '  android-emu screenshot [--out <path>] [--serial <serial>]\n' +
    '  android-emu ui-dump [--out <path>] [--serial <serial>]\n' +
    '  android-emu tap <x> <y> [--serial <serial>]\n' +
    '  android-emu swipe <x1> <y1> <x2> <y2> [duration_ms] [--serial <serial>]\n' +
    '  android-emu text <string> [--serial <serial>]\n' +
    '  android-emu key <keycode> [--serial <serial>]\n' +
    '  android-emu logcat [--package <pkg>] [--level <V|D|I|W|E|F>] [--lines <N>] [--clear] [--serial <serial>]\n' +
    '  android-emu doctor [--json]\n'
  );
  process.exit(exitCode);
}

function hasKvmAccess() {
  try {
    fs.accessSync('/dev/kvm', fs.constants.R_OK | fs.constants.W_OK);
    return true;
  } catch (_) {
    return false;
  }
}

function findBin(name) {
  const res = spawnSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' });
  return res.status === 0 ? res.stdout.trim() : null;
}

function runAdb(args, opts = {}) {
  const res = spawnSync('adb', args, {
    encoding: opts.binary ? undefined : 'utf8',
    maxBuffer: opts.maxBuffer || 32 * 1024 * 1024,
    env: { ...process.env, ...(opts.env || {}) },
  });
  if (res.error) {
    throw new Error(`failed to execute 'adb': ${res.error.message}`);
  }
  return res;
}

function detectSerial(explicitSerial) {
  if (explicitSerial) return explicitSerial;
  if (process.env.ANDROID_SERIAL) return process.env.ANDROID_SERIAL;
  const res = runAdb(['devices']);
  if (res.status === 0) {
    for (const line of String(res.stdout || '').split('\n')) {
      const m = /^(emulator-\d+)\s+device\b/.exec(line.trim());
      if (m) return m[1];
    }
  }
  return 'emulator-5554';
}

function copyDirRecursive(src, dst) {
  fs.mkdirSync(dst, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const srcPath = path.join(src, entry.name);
    const dstPath = path.join(dst, entry.name);
    if (entry.isDirectory()) {
      copyDirRecursive(srcPath, dstPath);
    } else if (entry.isSymbolicLink()) {
      fs.symlinkSync(fs.readlinkSync(srcPath), dstPath);
    } else {
      fs.copyFileSync(srcPath, dstPath);
    }
  }
}

function prepareWritableAvd(avdName, avdHome, templateDir, wipeData) {
  fs.mkdirSync(avdHome, { recursive: true });
  const dstIni = path.join(avdHome, `${avdName}.ini`);
  const dstAvdDir = path.join(avdHome, `${avdName}.avd`);

  if (wipeData) {
    try { fs.rmSync(dstAvdDir, { recursive: true, force: true }); } catch (_) {}
    try { fs.rmSync(dstIni, { force: true }); } catch (_) {}
  }

  if (!fs.existsSync(dstAvdDir) || !fs.existsSync(dstIni)) {
    const srcIni = path.join(templateDir, `${avdName}.ini`);
    const srcAvdDir = path.join(templateDir, `${avdName}.avd`);
    if (!fs.existsSync(srcAvdDir) || !fs.existsSync(srcIni)) {
      throw new Error(
        `AVD '${avdName}' not found in '${avdHome}' or template dir '${templateDir}'`
      );
    }
    copyDirRecursive(srcAvdDir, dstAvdDir);
    const iniText = fs.readFileSync(srcIni, 'utf8');
    const updatedIni = iniText
      .split(/\r?\n/)
      .map((line) => {
        if (line.startsWith('path=')) return `path=${dstAvdDir}`;
        if (line.startsWith('path.rel=')) return `path.rel=avd/${avdName}.avd`;
        return line;
      })
      .join('\n');
    fs.writeFileSync(dstIni, updatedIni.endsWith('\n') ? updatedIni : `${updatedIni}\n`, 'utf8');
  }

  return { dstIni, dstAvdDir };
}

function pidFileForPort(port) {
  return `/tmp/android-emu-${port}.pid`;
}

function logFileForPort(port) {
  return `/tmp/android-emu-${port}.log`;
}

function isDeviceBooted(serial) {
  const res = runAdb(['-s', serial, 'shell', 'getprop', 'sys.boot_completed']);
  return res.status === 0 && String(res.stdout || '').trim() === '1';
}

async function sleep(ms) {
  await new Promise((r) => setTimeout(r, ms));
}

async function cmdStart(args) {
  let avd = DEFAULT_AVD;
  let port = 5554;
  let timeoutSecs = null;
  let gpu = 'swiftshader_indirect';
  let forceNoAccel = false;
  let wipeData = false;
  let avdHome = DEFAULT_AVD_HOME;
  let templateDir = DEFAULT_TEMPLATE_DIR;

  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if (a === '--avd' && i + 1 < args.length) avd = args[++i];
    else if (a === '--port' && i + 1 < args.length) port = Number.parseInt(args[++i], 10);
    else if (a === '--timeout' && i + 1 < args.length) timeoutSecs = Number.parseInt(args[++i], 10);
    else if (a === '--gpu' && i + 1 < args.length) gpu = args[++i];
    else if (a === '--no-accel') forceNoAccel = true;
    else if (a === '--wipe-data') wipeData = true;
    else if (a === '--avd-home' && i + 1 < args.length) avdHome = args[++i];
    else if (a === '--template-dir' && i + 1 < args.length) templateDir = args[++i];
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }

  if (!Number.isFinite(port) || port < 5554 || port % 2 !== 0) {
    throw new Error(`invalid --port '${port}' (must be an even number >= 5554)`);
  }

  const serial = `emulator-${port}`;
  if (!wipeData && isDeviceBooted(serial)) {
    process.stdout.write(`Android emulator already running and booted (${serial})\n`);
    return;
  }

  prepareWritableAvd(avd, avdHome, templateDir, wipeData);
  const kvmAvailable = !forceNoAccel && hasKvmAccess();
  if (timeoutSecs === null) {
    timeoutSecs = kvmAvailable ? 180 : 360;
  }

  const emuArgs = [
    '-avd', avd,
    '-port', String(port),
    '-no-window',
    '-no-audio',
    '-no-boot-anim',
    '-no-snapshot',
    '-gpu', gpu,
    '-no-metrics',
  ];
  if (wipeData) emuArgs.push('-wipe-data');
  if (!kvmAvailable) {
    emuArgs.push('-no-accel');
    process.stderr.write(
      'android-emu: /dev/kvm is not accessible; falling back to software emulation (-no-accel, boot will be slower)\n'
    );
  }

  const logPath = logFileForPort(port);
  const pidPath = pidFileForPort(port);
  const logFd = fs.openSync(logPath, 'w', 0o644);
  const startedAt = Date.now();

  const child = spawn('emulator', emuArgs, {
    detached: true,
    stdio: ['ignore', logFd, logFd],
    env: {
      ...process.env,
      ANDROID_AVD_HOME: avdHome,
    },
  });
  fs.closeSync(logFd);

  let exitedEarly = false;
  let exitCode = null;
  child.on('exit', (code) => {
    exitedEarly = true;
    exitCode = code;
  });
  fs.writeFileSync(pidPath, `${child.pid}\n`, 'utf8');
  child.unref();

  runAdb(['start-server']);
  const deadline = Date.now() + timeoutSecs * 1000;
  while (Date.now() < deadline) {
    if (exitedEarly) {
      let tail = '';
      try { tail = fs.readFileSync(logPath, 'utf8').slice(-2000).trim(); } catch (_) {}
      throw new Error(
        `Android emulator exited early (code ${exitCode}) before finishing boot` +
        (tail ? `:\n${tail}` : '')
      );
    }
    if (isDeviceBooted(serial)) {
      // Disable system animations for deterministic UI testing and screenshots.
      for (const prop of [
        'window_animation_scale',
        'transition_animation_scale',
        'animator_duration_scale',
      ]) {
        runAdb(['-s', serial, 'shell', 'settings', 'put', 'global', prop, '0']);
      }
      const elapsed = ((Date.now() - startedAt) / 1000).toFixed(1);
      process.stdout.write(
        `Android emulator ready: ${serial} (avd=${avd}, kvm=${kvmAvailable ? 'enabled' : 'disabled'}, boot=${elapsed}s, log=${logPath})\n`
      );
      return;
    }
    await sleep(1000);
  }

  try { process.kill(child.pid, 'SIGTERM'); } catch (_) {}
  let tail = '';
  try { tail = fs.readFileSync(logPath, 'utf8').slice(-2000).trim(); } catch (_) {}
  throw new Error(
    `timed out after ${timeoutSecs}s waiting for Android emulator '${serial}' to boot` +
    (tail ? `:\n${tail}` : '')
  );
}

function cmdStop(args) {
  let serial = null;
  let port = null;
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if (a === '--serial' && i + 1 < args.length) serial = args[++i];
    else if (a === '--port' && i + 1 < args.length) port = Number.parseInt(args[++i], 10);
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }
  const targetSerial = serial || (port ? `emulator-${port}` : detectSerial(null));
  const portMatch = /^emulator-(\d+)$/.exec(targetSerial);
  const resolvedPort = port || (portMatch ? Number.parseInt(portMatch[1], 10) : 5554);

  runAdb(['-s', targetSerial, 'emu', 'kill']);
  const pidPath = pidFileForPort(resolvedPort);
  if (fs.existsSync(pidPath)) {
    const pid = Number.parseInt(fs.readFileSync(pidPath, 'utf8').trim(), 10);
    if (Number.isFinite(pid) && pid > 0) {
      try { process.kill(pid, 'SIGTERM'); } catch (_) {}
    }
    try { fs.unlinkSync(pidPath); } catch (_) {}
  }
  process.stdout.write(`Stopped Android emulator (${targetSerial})\n`);
}

function cmdInstall(args) {
  let apkPath = null;
  let launch = null;
  let grantPermissions = true;
  let serial = null;

  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if (a === '--launch' && i + 1 < args.length) launch = args[++i];
    else if (a === '--grant-permissions') grantPermissions = true;
    else if (a === '--no-grant-permissions') grantPermissions = false;
    else if (a === '--serial' && i + 1 < args.length) serial = args[++i];
    else if (!a.startsWith('-') && apkPath === null) apkPath = a;
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }
  if (!apkPath) throw new Error('install requires <apk-path>');
  if (!fs.existsSync(apkPath)) throw new Error(`APK not found: '${apkPath}'`);

  const targetSerial = detectSerial(serial);
  const installArgs = ['-s', targetSerial, 'install', '-r'];
  if (grantPermissions) installArgs.push('-g');
  installArgs.push(apkPath);

  const res = runAdb(installArgs);
  if (res.status !== 0) {
    throw new Error(`adb install failed: ${(res.stderr || res.stdout || '').trim()}`);
  }
  process.stdout.write(`Installed ${path.resolve(apkPath)} on ${targetSerial}\n`);

  if (launch) {
    let launchRes;
    if (launch.includes('/')) {
      launchRes = runAdb(['-s', targetSerial, 'shell', 'am', 'start', '-W', '-n', launch]);
    } else {
      launchRes = runAdb([
        '-s', targetSerial, 'shell', 'monkey',
        '-p', launch,
        '-c', 'android.intent.category.LAUNCHER',
        '1',
      ]);
    }
    if (launchRes.status !== 0) {
      throw new Error(`failed to launch '${launch}': ${(launchRes.stderr || launchRes.stdout || '').trim()}`);
    }
    process.stdout.write(`Launched ${launch} on ${targetSerial}\n`);
  }
}

function cmdScreenshot(args) {
  let outPath = '/tmp/android-screen.png';
  let serial = null;
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if ((a === '-o' || a === '--out') && i + 1 < args.length) outPath = args[++i];
    else if (a === '--serial' && i + 1 < args.length) serial = args[++i];
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }

  const targetSerial = detectSerial(serial);
  const res = runAdb(['-s', targetSerial, 'exec-out', 'screencap', '-p'], { binary: true });
  if (res.status !== 0 || !res.stdout || res.stdout.length === 0) {
    throw new Error(`screencap failed on ${targetSerial}: ${String(res.stderr || '').trim()}`);
  }
  const absOut = path.resolve(outPath);
  fs.mkdirSync(path.dirname(absOut), { recursive: true });
  fs.writeFileSync(absOut, res.stdout);
  process.stdout.write(`Saved Android screenshot (${res.stdout.length} bytes) to ${absOut}\n`);
}

function cmdUiDump(args) {
  let outPath = null;
  let serial = null;
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if ((a === '-o' || a === '--out') && i + 1 < args.length) outPath = args[++i];
    else if (a === '--serial' && i + 1 < args.length) serial = args[++i];
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }

  const targetSerial = detectSerial(serial);
  const dumpRes = runAdb(['-s', targetSerial, 'shell', 'uiautomator', 'dump', '/sdcard/window_dump.xml']);
  if (dumpRes.status !== 0) {
    throw new Error(`uiautomator dump failed: ${(dumpRes.stderr || dumpRes.stdout || '').trim()}`);
  }
  const catRes = runAdb(['-s', targetSerial, 'exec-out', 'cat', '/sdcard/window_dump.xml']);
  if (catRes.status !== 0) {
    throw new Error(`failed to read UI dump: ${(catRes.stderr || '').trim()}`);
  }
  const xml = String(catRes.stdout || '');
  if (outPath) {
    const absOut = path.resolve(outPath);
    fs.mkdirSync(path.dirname(absOut), { recursive: true });
    fs.writeFileSync(absOut, xml, 'utf8');
    process.stdout.write(`Saved UI hierarchy XML to ${absOut}\n`);
  } else {
    process.stdout.write(xml.endsWith('\n') ? xml : `${xml}\n`);
  }
}

function cmdInput(kind, args) {
  let serial = null;
  const positional = [];
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if (a === '--serial' && i + 1 < args.length) serial = args[++i];
    else positional.push(a);
  }
  const targetSerial = detectSerial(serial);
  let inputArgs;
  if (kind === 'tap') {
    if (positional.length !== 2) throw new Error('tap requires <x> <y>');
    inputArgs = ['tap', positional[0], positional[1]];
  } else if (kind === 'swipe') {
    if (positional.length < 4 || positional.length > 5) {
      throw new Error('swipe requires <x1> <y1> <x2> <y2> [duration_ms]');
    }
    inputArgs = ['swipe', ...positional];
  } else if (kind === 'key') {
    if (positional.length !== 1) throw new Error('key requires <keycode>');
    inputArgs = ['keyevent', positional[0]];
  } else if (kind === 'text') {
    if (positional.length === 0) throw new Error('text requires <string>');
    const encoded = positional.join(' ').replace(/ /g, '%s');
    inputArgs = ['text', encoded];
  } else {
    throw new Error(`unsupported input kind '${kind}'`);
  }

  const res = runAdb(['-s', targetSerial, 'shell', 'input', ...inputArgs]);
  if (res.status !== 0) {
    throw new Error(`adb shell input ${kind} failed: ${(res.stderr || res.stdout || '').trim()}`);
  }
}

function cmdLogcat(args) {
  let pkg = null;
  let level = null;
  let lines = 200;
  let clear = false;
  let serial = null;

  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '-h' || a === '--help') usage(0);
    else if (a === '--package' && i + 1 < args.length) pkg = args[++i];
    else if (a === '--level' && i + 1 < args.length) level = args[++i];
    else if (a === '--lines' && i + 1 < args.length) lines = Number.parseInt(args[++i], 10);
    else if (a === '--clear') clear = true;
    else if (a === '--serial' && i + 1 < args.length) serial = args[++i];
    else throw new Error(`unknown or incomplete option: '${a}'`);
  }

  const targetSerial = detectSerial(serial);
  if (clear) {
    const res = runAdb(['-s', targetSerial, 'logcat', '-c']);
    if (res.status !== 0) {
      throw new Error(`adb logcat -c failed: ${(res.stderr || '').trim()}`);
    }
    process.stdout.write(`Cleared logcat buffer on ${targetSerial}\n`);
    return;
  }

  const logArgs = ['-s', targetSerial, 'logcat', '-d', '-t', String(lines)];
  if (pkg) {
    const pidRes = runAdb(['-s', targetSerial, 'shell', 'pidof', '-s', pkg]);
    const pid = pidRes.status === 0 ? String(pidRes.stdout || '').trim() : '';
    if (pid) {
      logArgs.push(`--pid=${pid}`);
    }
  }
  if (level) {
    logArgs.push(`*:${level}`);
  }

  const res = runAdb(logArgs);
  if (res.status !== 0) {
    throw new Error(`adb logcat failed: ${(res.stderr || '').trim()}`);
  }
  process.stdout.write(String(res.stdout || ''));
}

function cmdDoctor(args) {
  const asJson = args.includes('--json');
  const adbPath = findBin('adb');
  const emuPath = findBin('emulator');
  const sdkmgrPath = findBin('sdkmanager');
  const avdmgrPath = findBin('avdmanager');
  const javaPath = findBin('java');
  const templateIni = path.join(DEFAULT_TEMPLATE_DIR, `${DEFAULT_AVD}.ini`);
  const templateDirExists = fs.existsSync(path.join(DEFAULT_TEMPLATE_DIR, `${DEFAULT_AVD}.avd`)) && fs.existsSync(templateIni);
  const kvm = hasKvmAccess();

  let runningDevices = [];
  if (adbPath) {
    const devRes = runAdb(['devices']);
    if (devRes.status === 0) {
      runningDevices = String(devRes.stdout || '')
        .split('\n')
        .map((l) => l.trim())
        .filter((l) => /^emulator-\d+\s+/.test(l));
    }
  }

  const info = {
    ok: Boolean(adbPath && emuPath && javaPath && templateDirExists),
    androidHome: process.env.ANDROID_HOME || process.env.ANDROID_SDK_ROOT || null,
    defaultAvd: DEFAULT_AVD,
    avdTemplateReady: templateDirExists,
    kvmAccessible: kvm,
    java: javaPath,
    adb: adbPath,
    emulator: emuPath,
    sdkmanager: sdkmgrPath,
    avdmanager: avdmgrPath,
    runningDevices,
  };

  if (asJson) {
    process.stdout.write(`${JSON.stringify(info, null, 2)}\n`);
  } else {
    process.stdout.write(
      `android-emu doctor: ${info.ok ? 'OK' : 'NOT READY'}\n` +
      `  ANDROID_HOME: ${info.androidHome || 'unset'}\n` +
      `  default AVD:  ${info.defaultAvd} (${info.avdTemplateReady ? 'ready' : 'missing'})\n` +
      `  /dev/kvm:     ${info.kvmAccessible ? 'accessible (hardware accelerated)' : 'unavailable (software fallback)'}\n` +
      `  java:         ${info.java || 'missing'}\n` +
      `  adb:          ${info.adb || 'missing'}\n` +
      `  emulator:     ${info.emulator || 'missing'}\n`
    );
  }
  if (!info.ok) process.exitCode = 1;
}

async function main() {
  const args = process.argv.slice(2);
  const sub = args[0];
  if (!sub || sub === '-h' || sub === '--help') usage(0);
  switch (sub) {
    case 'start': return await cmdStart(args.slice(1));
    case 'stop': return cmdStop(args.slice(1));
    case 'install': return cmdInstall(args.slice(1));
    case 'screenshot': return cmdScreenshot(args.slice(1));
    case 'ui-dump': return cmdUiDump(args.slice(1));
    case 'tap': return cmdInput('tap', args.slice(1));
    case 'swipe': return cmdInput('swipe', args.slice(1));
    case 'text': return cmdInput('text', args.slice(1));
    case 'key': return cmdInput('key', args.slice(1));
    case 'logcat': return cmdLogcat(args.slice(1));
    case 'doctor': return cmdDoctor(args.slice(1));
    default:
      throw new Error(`unknown subcommand '${sub}'`);
  }
}

main().catch((err) => {
  process.stderr.write(`android-emu: ${err.message || err}\n`);
  process.exit(1);
});
"#;

/// Result of inspecting a Docker image in the local daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImagePresence {
    /// Image exists and satisfies any requested capability checks.
    Present,
    /// Image exists, but lacks `isolate-net-init` support.
    OutdatedNetInit,
    /// Image exists, but lacks the `isolate-comms-server` / `comms` support.
    OutdatedComms,
    /// Image exists, but lacks the pre-installed Pi coding agent (`pi`).
    OutdatedPi,
    /// Image does not exist locally.
    Missing,
}

/// Complete plan for building or rebuilding the `"isolate"` Docker image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildImagePlan {
    pub image_tag: String,
    pub base_image: String,
    pub force_rebuild: bool,
    pub dockerfile: String,
    pub program: String,
    pub args: Vec<String>,
}

impl BuildImagePlan {
    /// Attaches a live host build-cache HTTP server (`--network=host` and `--build-arg`s) to
    /// this Docker build invocation.
    pub fn with_build_cache(mut self, cache_url: &str, cache_token: &str) -> Self {
        let insert_idx = self
            .args
            .iter()
            .position(|a| a == "-t")
            .unwrap_or_else(|| self.args.len().saturating_sub(1));
        let cache_args = [
            "--network=host".to_string(),
            "--build-arg".to_string(),
            format!("{AI_BUILD_CACHE_URL_ARG}={cache_url}"),
            "--build-arg".to_string(),
            format!("{AI_BUILD_CACHE_TOKEN_ARG}={cache_token}"),
        ];
        self.args.splice(insert_idx..insert_idx, cache_args);
        self
    }

    /// Formats the `docker build` invocation as a shell-escaped command string.
    pub fn format_shell_command(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .map(shell_escape)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Executes `docker build` by streaming `self.dockerfile` to its standard input.
    pub fn execute(&self) -> Result<()> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| {
                format!(
                    "failed to execute '{}' to build Docker image '{}'",
                    self.program, self.image_tag
                )
            })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(self.dockerfile.as_bytes()).with_context(|| {
                format!(
                    "failed to write Dockerfile to '{}' while building '{}'",
                    self.program, self.image_tag
                )
            })?;
        }

        let status = child.wait().with_context(|| {
            format!(
                "failed while waiting for '{}' build of '{}'",
                self.program, self.image_tag
            )
        })?;

        if !status.success() {
            match status.code() {
                Some(code) => bail!(
                    "docker build failed for image '{}' (exit code {})",
                    self.image_tag,
                    code
                ),
                None => bail!(
                    "docker build for image '{}' was terminated by a signal",
                    self.image_tag
                ),
            }
        }

        Ok(())
    }
}

fn format_dockerfile_printf_script(script: &str, dest_path: &str) -> String {
    let mut out = String::from("RUN printf '%s\\n' \\\n");
    for line in script.lines() {
        let escaped = line.replace('\'', "'\\''");
        out.push_str(&format!("    '{escaped}' \\\n"));
    }
    out.push_str(&format!(
        "    > {dest_path} \\\n    && chmod 0755 {dest_path}\n"
    ));
    out
}

/// Generates the Dockerfile for the `"isolate"` container image based on `ubuntu_base_image`,
/// installing up-to-date Node.js, Bun, Rust toolchains (including ARM64 cross-compilation targets
/// and GCC cross-linker for Raspberry Pi), captive Chromium + Playwright + visual verification
/// tools (`webcheck`, ImageMagick, Xvfb, fonts, `jq`), Android SDK + headless Android emulator +
/// pre-baked AVD (`android-emu`), the local-network firewall init helper, and the inter-agent
/// communication server and CLI.
pub fn generate_dockerfile(ubuntu_base_image: &str) -> String {
    let build_cache_helper_install =
        format_dockerfile_printf_script(AI_BUILD_CACHE_HELPER_SCRIPT, AI_BUILD_CACHE_HELPER_PATH);
    let net_init_install =
        format_dockerfile_printf_script(ISOLATE_NET_INIT_SCRIPT, ISOLATE_NET_INIT_PATH);
    let comms_server_install =
        format_dockerfile_printf_script(ISOLATE_COMMS_SERVER_SCRIPT, ISOLATE_COMMS_SERVER_PATH);
    let comms_cli_install =
        format_dockerfile_printf_script(ISOLATE_COMMS_CLI_SCRIPT, ISOLATE_COMMS_CLI_PATH);
    let chrome_wrapper_install =
        format_dockerfile_printf_script(ISOLATE_CHROME_WRAPPER_SCRIPT, ISOLATE_CHROME_WRAPPER_PATH);
    let webcheck_cli_install =
        format_dockerfile_printf_script(ISOLATE_WEBCHECK_CLI_SCRIPT, ISOLATE_WEBCHECK_CLI_PATH);
    let android_emu_cli_install =
        format_dockerfile_printf_script(ISOLATE_ANDROID_EMU_CLI_SCRIPT, ISOLATE_ANDROID_EMU_CLI_PATH);

    format!(
        r#"FROM {ubuntu_base_image}

LABEL {ISOLATE_NET_INIT_LABEL}="1" \
      {ISOLATE_COMMS_LABEL}="1" \
      {ISOLATE_BROWSER_LABEL}="1" \
      {ISOLATE_ANDROID_LABEL}="1" \
      {ISOLATE_PI_LABEL}="1" \
      {ISOLATE_RUST_ARM64_LABEL}="1"

ENV DEBIAN_FRONTEND=noninteractive
ENV SHELL=/bin/bash \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER={RUST_ARM64_LINKER} \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER={RUST_ARM64_LINKER} \
    CC_aarch64_unknown_linux_gnu={RUST_ARM64_LINKER} \
    CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    PKG_CONFIG_ALLOW_CROSS=1 \
    BUN_INSTALL=/usr/local/bun \
    NODE_PATH=/usr/local/lib/node_modules \
    PLAYWRIGHT_BROWSERS_PATH={PLAYWRIGHT_BROWSERS_PATH} \
    CHROME_BIN={ISOLATE_CHROME_WRAPPER_PATH} \
    CHROMIUM_PATH={ISOLATE_CHROME_WRAPPER_PATH} \
    PUPPETEER_EXECUTABLE_PATH={ISOLATE_CHROME_WRAPPER_PATH} \
    PUPPETEER_SKIP_DOWNLOAD=true \
    ANDROID_HOME={ANDROID_HOME_PATH} \
    ANDROID_SDK_ROOT={ANDROID_HOME_PATH} \
    ANDROID_AVD_TEMPLATE_DIR={ANDROID_AVD_TEMPLATE_DIR} \
    ANDROID_DEFAULT_AVD={ANDROID_DEFAULT_AVD_NAME} \
    PATH={ANDROID_HOME_PATH}/cmdline-tools/latest/bin:{ANDROID_HOME_PATH}/platform-tools:{ANDROID_HOME_PATH}/emulator:{ANDROID_HOME_PATH}/build-tools/{ANDROID_DEFAULT_API_LEVEL}.0.0:/usr/local/cargo/bin:/usr/local/bun/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# Bootstrap curl/ca-certificates and keep APT .deb archives during build steps so they can be cached on the host
RUN rm -f /etc/apt/apt.conf.d/docker-clean \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
    && rm -rf /var/lib/apt/lists/*

# Stage temporary host build-download cache helper (removed before the final layer finishes)
{build_cache_helper_install}
ARG {AI_BUILD_CACHE_URL_ARG}=""
ARG {AI_BUILD_CACHE_TOKEN_ARG}=""

RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && ai_cache_apt_restore \
    && apt_before="$(find /var/cache/apt/archives -maxdepth 1 -name '*.deb' 2>/dev/null | wc -l)" \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        build-essential \
        ca-certificates \
        curl \
        fontconfig \
        fonts-dejavu-core \
        fonts-liberation \
        fonts-noto-color-emoji \
        git \
        gnupg \
        imagemagick \
        iproute2 \
        iptables \
        jq \
        libgl1 \
        libglu1-mesa \
        libnss3 \
        libpulse0 \
        libssl-dev \
        libxcomposite1 \
        libxcursor1 \
        libxi6 \
        libxkbfile1 \
        libxtst6 \
        make \
        nftables \
        openjdk-17-jdk-headless \
        openssh-client \
        pkg-config \
        python3 \
        ripgrep \
        unzip \
        xvfb \
        xz-utils \
    && ai_cache_apt_save "$apt_before" \
    && rm -rf /var/cache/apt/archives/*.deb /var/lib/apt/lists/* \
    && bash --version | head -n 1 \
    && make --version | head -n 1 \
    && python3 --version \
    && rg --version | head -n 1 \
    && ssh -V 2>&1

# Install latest Node.js (node, npm, npx, corepack), caching the tarball in ~/.cache/ai
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && arch="$(dpkg --print-architecture)" \
    && case "$arch" in \
         amd64) node_arch="x64" ;; \
         arm64) node_arch="arm64" ;; \
         *) echo "Unsupported architecture for Node.js: $arch" >&2; exit 1 ;; \
       esac \
    && node_tarball="$(curl -fsSL https://nodejs.org/dist/latest/SHASUMS256.txt | grep -oE "node-v[0-9]+\.[0-9]+\.[0-9]+-linux-${{node_arch}}\.tar\.xz" | head -n 1)" \
    && test -n "$node_tarball" \
    && node_cache_key="node/${{node_tarball}}" \
    && if ai_cache_get "$node_cache_key" /tmp/node.tar.xz; then \
         echo "Using cached Node.js tarball (${{node_cache_key}})"; \
       else \
         curl -fsSL "https://nodejs.org/dist/latest/${{node_tarball}}" -o /tmp/node.tar.xz \
         && ai_cache_put "$node_cache_key" /tmp/node.tar.xz; \
       fi \
    && tar -xJf /tmp/node.tar.xz --no-same-owner --strip-components=1 -C /usr/local \
    && rm -f /tmp/node.tar.xz \
    && node --version \
    && npm --version

# Install Pi coding agent (`pi`) globally
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && ai_cache_npm_restore \
    && npm_before="$(find /tmp/npm-cache -type f 2>/dev/null | wc -l)" \
    && npm_config_cache=/tmp/npm-cache npm install -g --ignore-scripts @earendil-works/pi-coding-agent \
    && ai_cache_npm_save "$npm_before" \
    && rm -rf /tmp/npm-cache \
    && chmod -R a+rX /usr/local/lib/node_modules /usr/local/bin \
    && pi --version

# Install Playwright, @playwright/test, and captive Chromium browser with OS dependencies.
# Wrap installed Chromium binaries with container-safe flags so bare `chromium.launch()` works
# cleanly under `--cap-drop=ALL --security-opt=no-new-privileges:true` as a non-root UID.
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && arch="$(dpkg --print-architecture)" \
    && ai_cache_npm_restore \
    && npm_before="$(find /tmp/npm-cache -type f 2>/dev/null | wc -l)" \
    && npm_config_cache=/tmp/npm-cache npm install -g playwright@latest @playwright/test@latest \
    && ai_cache_npm_save "$npm_before" \
    && rm -rf /tmp/npm-cache \
    && ai_cache_apt_restore \
    && apt_before="$(find /var/cache/apt/archives -maxdepth 1 -name '*.deb' 2>/dev/null | wc -l)" \
    && pw_ver="$(playwright --version | awk '{{print $2}}' | tr -cd 'A-Za-z0-9._-')" \
    && pw_cache_key="playwright/chromium-${{pw_ver:-latest}}-${{arch}}.tar" \
    && mkdir -p "${{PLAYWRIGHT_BROWSERS_PATH}}" \
    && if ai_cache_extract "$pw_cache_key" "${{PLAYWRIGHT_BROWSERS_PATH}}"; then \
         echo "Restored Playwright Chromium from host cache (${{pw_cache_key}})" \
         && (playwright install-deps chromium \
             || PLAYWRIGHT_HOST_PLATFORM_OVERRIDE=ubuntu24 playwright install-deps chromium); \
       else \
         (playwright install --with-deps chromium \
          || PLAYWRIGHT_HOST_PLATFORM_OVERRIDE=ubuntu24 playwright install --with-deps chromium) \
         && ai_cache_store_dir "$pw_cache_key" "${{PLAYWRIGHT_BROWSERS_PATH}}"; \
       fi \
    && ai_cache_apt_save "$apt_before" \
    && for bin in \
         "${{PLAYWRIGHT_BROWSERS_PATH}}"/chromium-*/chrome-linux*/chrome \
         "${{PLAYWRIGHT_BROWSERS_PATH}}"/chromium_headless_shell-*/chrome-linux*/headless_shell \
         "${{PLAYWRIGHT_BROWSERS_PATH}}"/chromium_headless_shell-*/chrome-linux*/chrome-headless-shell; do \
         if [ -f "$bin" ] && [ -x "$bin" ] && [ ! -f "${{bin}}.real" ]; then \
           mv "$bin" "${{bin}}.real" \
           && printf '#!/bin/sh\nexec "%s.real" --no-sandbox --disable-setuid-sandbox --disable-dev-shm-usage "$@"\n' "$bin" > "$bin" \
           && chmod 0755 "$bin"; \
         fi; \
       done \
    && rm -rf /var/cache/apt/archives/*.deb /var/lib/apt/lists/* \
    && chmod -R a+rX "${{PLAYWRIGHT_BROWSERS_PATH}}" /usr/local/lib/node_modules \
    && playwright --version

# Install Android SDK command-line tools, platform-tools (adb), build-tools, headless emulator,
# API {ANDROID_DEFAULT_API_LEVEL} Google APIs system image, and a pre-baked Pixel AVD template.
# Caches the downloaded command-line tools zip and installed SDK tree in ~/.cache/ai/android/.
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && arch="$(dpkg --print-architecture)" \
    && case "$arch" in \
         amd64) android_abi="x86_64" ;; \
         arm64) android_abi="arm64-v8a" ;; \
         *) echo "Unsupported architecture for Android emulator: $arch" >&2; exit 1 ;; \
       esac \
    && mkdir -p "${{ANDROID_HOME}}" "${{ANDROID_AVD_TEMPLATE_DIR}}" \
    && android_cache_key="android/sdk-api{ANDROID_DEFAULT_API_LEVEL}-${{android_abi}}.tar" \
    && if ai_cache_extract "$android_cache_key" "${{ANDROID_HOME}}"; then \
         echo "Restored Android SDK from host cache (${{android_cache_key}})"; \
       else \
         rm -rf "${{ANDROID_HOME}}"/* \
         && mkdir -p "${{ANDROID_HOME}}/cmdline-tools" \
         && cmdtools_zip="$(curl -fsSL https://dl.google.com/android/repository/repository2-3.xml | grep -oE 'commandlinetools-linux-[0-9]+_latest\.zip' | sort -t- -k3 -n | tail -n 1 || true)" \
         && cmdtools_zip="${{cmdtools_zip:-commandlinetools-linux-11076708_latest.zip}}" \
         && if ai_cache_get "android/${{cmdtools_zip}}" /tmp/android-cmdtools.zip; then \
              echo "Using cached Android command-line tools (android/${{cmdtools_zip}})"; \
            else \
              curl -fsSL "https://dl.google.com/android/repository/${{cmdtools_zip}}" -o /tmp/android-cmdtools.zip \
              && ai_cache_put "android/${{cmdtools_zip}}" /tmp/android-cmdtools.zip; \
            fi \
         && unzip -q /tmp/android-cmdtools.zip -d "${{ANDROID_HOME}}/cmdline-tools" \
         && mv "${{ANDROID_HOME}}/cmdline-tools/cmdline-tools" "${{ANDROID_HOME}}/cmdline-tools/latest" \
         && rm -f /tmp/android-cmdtools.zip \
         && (yes || true) | sdkmanager --sdk_root="${{ANDROID_HOME}}" --licenses >/dev/null \
         && sdkmanager --sdk_root="${{ANDROID_HOME}}" \
              "platform-tools" \
              "emulator" \
              "platforms;android-{ANDROID_DEFAULT_API_LEVEL}" \
              "build-tools;{ANDROID_DEFAULT_API_LEVEL}.0.0" \
              "system-images;android-{ANDROID_DEFAULT_API_LEVEL};google_apis;${{android_abi}}" \
         && ai_cache_store_dir "$android_cache_key" "${{ANDROID_HOME}}"; \
       fi \
    && (echo "no" | ANDROID_AVD_HOME="${{ANDROID_AVD_TEMPLATE_DIR}}" avdmanager create avd \
          --force \
          --name "${{ANDROID_DEFAULT_AVD}}" \
          --package "system-images;android-{ANDROID_DEFAULT_API_LEVEL};google_apis;${{android_abi}}" \
          --device "pixel_6" \
        || echo "no" | ANDROID_AVD_HOME="${{ANDROID_AVD_TEMPLATE_DIR}}" avdmanager create avd \
          --force \
          --name "${{ANDROID_DEFAULT_AVD}}" \
          --package "system-images;android-{ANDROID_DEFAULT_API_LEVEL};google_apis;${{android_abi}}") \
    && {{ \
         printf 'hw.keyboard=yes\n'; \
         printf 'hw.gpu.enabled=yes\n'; \
         printf 'hw.gpu.mode=swiftshader_indirect\n'; \
         printf 'hw.ramSize=2048\n'; \
         printf 'disk.dataPartition.size=2048M\n'; \
       }} >> "${{ANDROID_AVD_TEMPLATE_DIR}}/${{ANDROID_DEFAULT_AVD}}.avd/config.ini" \
    && chmod -R a+rX "${{ANDROID_HOME}}" "${{ANDROID_AVD_TEMPLATE_DIR}}" \
    && adb version \
    && emulator -version | head -n 2

# Install latest Bun (bun, bunx), caching /usr/local/bun by release tag in ~/.cache/ai/bun/
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && arch="$(dpkg --print-architecture)" \
    && bun_tag="$(curl -fsSI -o /dev/null -w '%{{url_effective}}' -L https://github.com/oven-sh/bun/releases/latest 2>/dev/null | sed 's#.*/##' | tr -cd 'A-Za-z0-9._-' || true)" \
    && bun_cache_key="bun/bun-${{bun_tag:-latest}}-${{arch}}.tar" \
    && if ai_cache_extract "$bun_cache_key" /usr/local/bun; then \
         echo "Restored Bun from host cache (${{bun_cache_key}})"; \
       else \
         rm -rf /usr/local/bun \
         && curl -fsSL https://bun.sh/install | bash \
         && ai_cache_store_dir "$bun_cache_key" /usr/local/bun; \
       fi \
    && chmod -R a+rX /usr/local/bun \
    && bun --version

# Install ARM64 (aarch64) C/C++ cross-compilation toolchain on non-arm64 hosts (native on arm64)
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && arch="$(dpkg --print-architecture)" \
    && if [ "$arch" != "arm64" ]; then \
         ai_cache_apt_restore \
         && apt_before="$(find /var/cache/apt/archives -maxdepth 1 -name '*.deb' 2>/dev/null | wc -l)" \
         && apt-get update \
         && apt-get install -y --no-install-recommends \
              gcc-aarch64-linux-gnu \
              g++-aarch64-linux-gnu \
              libc6-dev-arm64-cross \
         && ai_cache_apt_save "$apt_before" \
         && rm -rf /var/cache/apt/archives/*.deb /var/lib/apt/lists/*; \
       fi \
    && {RUST_ARM64_LINKER} --version | head -n 1

# Install latest stable Rust toolchain (rustc, cargo, rustfmt, clippy) plus ARM64 cross-compilation targets
RUN . {AI_BUILD_CACHE_HELPER_PATH} \
    && arch="$(dpkg --print-architecture)" \
    && rust_date="$(curl -fsSL https://static.rust-lang.org/dist/channel-rust-stable-date.txt 2>/dev/null | tr -cd '0-9-' || true)" \
    && rust_cache_key="rust/toolchain-${{rust_date:-latest}}-${{arch}}-arm64.tar" \
    && if ai_cache_extract "$rust_cache_key" /usr/local; then \
         echo "Restored Rust toolchain from host cache (${{rust_cache_key}})"; \
       else \
         rm -rf /usr/local/rustup /usr/local/cargo \
         && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile default \
         && rustup target add {RUST_ARM64_GNU_TARGET} {RUST_ARM64_MUSL_TARGET} \
         && tar -cf - -C /usr/local rustup cargo | ai_cache_put "$rust_cache_key" -; \
       fi \
    && {{ \
         printf '[target.{RUST_ARM64_GNU_TARGET}]\n'; \
         printf 'linker = "{RUST_ARM64_LINKER}"\n\n'; \
         printf '[target.{RUST_ARM64_MUSL_TARGET}]\n'; \
         printf 'linker = "{RUST_ARM64_LINKER}"\n'; \
       }} > /usr/local/cargo/config.toml \
    && printf 'fn main() {{ println!("arm64 ok"); }}\n' > /tmp/arm64-smoke.rs \
    && rustc --target {RUST_ARM64_GNU_TARGET} -C linker={RUST_ARM64_LINKER} /tmp/arm64-smoke.rs -o /tmp/arm64-gnu-smoke \
    && rustc --target {RUST_ARM64_MUSL_TARGET} -C linker={RUST_ARM64_LINKER} /tmp/arm64-smoke.rs -o /tmp/arm64-musl-smoke \
    && readelf -h /tmp/arm64-gnu-smoke | grep -qi aarch64 \
    && readelf -h /tmp/arm64-musl-smoke | grep -qi aarch64 \
    && rm -f /tmp/arm64-smoke.rs /tmp/arm64-gnu-smoke /tmp/arm64-musl-smoke \
    && chmod -R a+rX /usr/local/rustup \
    && chmod -R a+rwX /usr/local/cargo \
    && rustc --version \
    && cargo --version \
    && rustfmt --version \
    && cargo clippy --version \
    && rustup target list --installed

# Install network-isolation init helper (blocks local/private networks, then drops privileges via setpriv)
{net_init_install}
# Install captive Chromium wrapper and standard browser aliases, and clean up build cache helper
{chrome_wrapper_install}RUN ln -sf {ISOLATE_CHROME_WRAPPER_PATH} /usr/local/bin/chromium-browser \
    && ln -sf {ISOLATE_CHROME_WRAPPER_PATH} /usr/local/bin/google-chrome \
    && ln -sf {ISOLATE_CHROME_WRAPPER_PATH} /usr/local/bin/chrome \
    && rm -f {AI_BUILD_CACHE_HELPER_PATH}

# Install visual web-application verification CLI (`webcheck`)
{webcheck_cli_install}
# Install Android emulator management & observation CLI (`android-emu`)
{android_emu_cli_install}
# Install inter-agent communication server and CLI helper
{comms_server_install}
{comms_cli_install}"#
    )
}

/// Constructs a `BuildImagePlan` for `ai build` (`force_rebuild = false`) or
/// `ai rebuild` (`force_rebuild = true`).
pub fn plan_image_build(
    ubuntu_version: Option<&str>,
    force_rebuild: bool,
) -> Result<BuildImagePlan> {
    let base_image = ubuntu_image(ubuntu_version.unwrap_or(DEFAULT_UBUNTU_VERSION))?;
    let dockerfile = generate_dockerfile(&base_image);
    let image_tag = DEFAULT_ISOLATE_IMAGE.to_string();

    let mut args = vec!["build".to_string()];
    if force_rebuild {
        args.push("--no-cache".to_string());
        args.push("--pull".to_string());
    }
    args.push("-t".to_string());
    args.push(image_tag.clone());
    args.push("-".to_string());

    Ok(BuildImagePlan {
        image_tag,
        base_image,
        force_rebuild,
        dockerfile,
        program: "docker".to_string(),
        args,
    })
}

/// Checks whether `image` exists in the local Docker daemon via `docker image inspect`.
///
/// When `require_net_init` / `require_comms` / `require_pi` is `true`, inspects JSON output from
/// `docker image inspect` to verify the image carries the corresponding capability labels.
pub fn inspect_docker_image_with_all_requirements(
    image: &str,
    require_net_init: bool,
    require_comms: bool,
    require_pi: bool,
) -> Result<ImagePresence> {
    let output = Command::new("docker")
        .args(["image", "inspect", image])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| {
            format!(
                "failed to execute 'docker' while checking for image '{}'",
                image
            )
        })?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        if trimmed.starts_with('[') {
            if require_net_init && !trimmed.contains(ISOLATE_NET_INIT_LABEL) {
                return Ok(ImagePresence::OutdatedNetInit);
            }
            if require_comms && !trimmed.contains(ISOLATE_COMMS_LABEL) {
                return Ok(ImagePresence::OutdatedComms);
            }
            if require_pi
                && is_default_isolate_image(image)
                && !trimmed.contains(ISOLATE_PI_LABEL)
            {
                return Ok(ImagePresence::OutdatedPi);
            }
        }
        return Ok(ImagePresence::Present);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let lower = stderr.to_ascii_lowercase();
    let is_missing_msg = lower.contains("no such image")
        || lower.contains("no such object")
        || lower.contains("not found")
        || lower.contains("unable to find image");
    let is_daemon_error = lower.contains("cannot connect")
        || lower.contains("permission denied")
        || lower.contains("is the docker daemon running")
        || lower.contains("dial unix")
        || lower.contains("error during connect");

    if is_daemon_error && !is_missing_msg {
        bail!(
            "failed to inspect Docker image '{}': {}",
            image,
            stderr.trim()
        );
    }

    Ok(ImagePresence::Missing)
}

/// Checks whether `image` exists in the local Docker daemon via `docker image inspect`.
///
/// When `require_net_init` / `require_comms` is `true`, inspects JSON output from
/// `docker image inspect` to verify the image carries `ISOLATE_NET_INIT_LABEL` /
/// `ISOLATE_COMMS_LABEL`.
pub fn inspect_docker_image_with_requirements(
    image: &str,
    require_net_init: bool,
    require_comms: bool,
) -> Result<ImagePresence> {
    inspect_docker_image_with_all_requirements(image, require_net_init, require_comms, false)
}

/// Checks whether `image` exists in the local Docker daemon via `docker image inspect`.
pub fn inspect_docker_image(image: &str, require_net_init: bool) -> Result<ImagePresence> {
    inspect_docker_image_with_requirements(image, require_net_init, false)
}

/// Checks whether `image` exists in the local Docker daemon.
pub fn check_docker_image_exists(image: &str) -> Result<ImagePresence> {
    inspect_docker_image(image, false)
}

fn is_default_isolate_image(image: &str) -> bool {
    image == DEFAULT_ISOLATE_IMAGE || image == format!("{DEFAULT_ISOLATE_IMAGE}:latest")
}

/// Verifies that `image` exists locally in Docker and satisfies requested `isolate-net-init`,
/// `isolate-comms-server`, and `pi` capability checks.
pub fn ensure_docker_image_ready_with_pi(
    image: &str,
    require_net_init: bool,
    require_comms: bool,
    require_pi: bool,
    config_path: Option<&Path>,
) -> Result<()> {
    match inspect_docker_image_with_all_requirements(
        image,
        require_net_init,
        require_comms,
        require_pi,
    )? {
        ImagePresence::Present => Ok(()),
        ImagePresence::OutdatedNetInit => {
            if is_default_isolate_image(image) {
                bail!(
                    "Docker image '{}' was built without local-network isolation support ('{}' not found). Run 'ai rebuild' to update it.",
                    image,
                    ISOLATE_NET_INIT_PATH
                );
            } else {
                let cfg_display = match config_path {
                    Some(path) => path.display().to_string(),
                    None => "~/.config/ai/isolate.yaml".to_string(),
                };
                bail!(
                    "'{}' was not found in Docker image '{}' (missing local-network isolation support). You may have an old config file at '{}'; please delete it and try again.",
                    ISOLATE_NET_INIT_PATH,
                    image,
                    cfg_display
                );
            }
        }
        ImagePresence::OutdatedComms => {
            if is_default_isolate_image(image) {
                bail!(
                    "Docker image '{}' was built without the inter-agent communication server ('{}' not found). Run 'ai rebuild' to update it.",
                    image,
                    ISOLATE_COMMS_SERVER_PATH
                );
            } else {
                let cfg_display = match config_path {
                    Some(path) => path.display().to_string(),
                    None => "~/.config/ai/isolate.yaml".to_string(),
                };
                bail!(
                    "'{}' was not found in Docker image '{}' (missing inter-agent communication server). You may have an old config file at '{}'; please delete it and try again.",
                    ISOLATE_COMMS_SERVER_PATH,
                    image,
                    cfg_display
                );
            }
        }
        ImagePresence::OutdatedPi => {
            if is_default_isolate_image(image) {
                bail!(
                    "Docker image '{}' was built without the Pi coding agent ('{}' not found). Run 'ai rebuild' to update it.",
                    image,
                    ISOLATE_PI_BIN_PATH
                );
            } else {
                let cfg_display = match config_path {
                    Some(path) => path.display().to_string(),
                    None => "~/.config/ai/isolate.yaml".to_string(),
                };
                bail!(
                    "'{}' was not found in Docker image '{}' (missing the Pi coding agent). You may have an old config file at '{}'; please delete it and try again.",
                    ISOLATE_PI_BIN_PATH,
                    image,
                    cfg_display
                );
            }
        }
        ImagePresence::Missing => {
            if is_default_isolate_image(image) {
                bail!(
                    "Docker image '{}' does not exist. Run 'ai build' to build it first.",
                    image
                );
            } else if let Some(path) = config_path {
                bail!(
                    "Docker image '{}' (configured in '{}') does not exist. Run 'ai build' to build the default '{}' image, or build/pull '{}'.",
                    image,
                    path.display(),
                    DEFAULT_ISOLATE_IMAGE,
                    image
                );
            } else {
                bail!(
                    "Docker image '{}' does not exist. Run 'ai build' to build the default '{}' image, or build/pull '{}'.",
                    image,
                    DEFAULT_ISOLATE_IMAGE,
                    image
                );
            }
        }
    }
}

/// Verifies that `image` exists locally in Docker and satisfies requested `isolate-net-init`
/// and `isolate-comms-server` capability checks.
pub fn ensure_docker_image_ready_for(
    image: &str,
    require_net_init: bool,
    require_comms: bool,
    config_path: Option<&Path>,
) -> Result<()> {
    ensure_docker_image_ready_with_pi(image, require_net_init, require_comms, false, config_path)
}

/// Verifies that `image` exists locally in Docker (and supports local-network isolation when
/// `require_net_init` is `true`), returning an actionable error advising `ai build`, `ai rebuild`,
/// or deleting an outdated config file at `config_path` (without deleting it).
pub fn ensure_docker_image_ready_with_config(
    image: &str,
    require_net_init: bool,
    config_path: Option<&Path>,
) -> Result<()> {
    ensure_docker_image_ready_for(image, require_net_init, false, config_path)
}

/// Verifies that `image` exists locally in Docker (and supports local-network isolation when
/// `require_net_init` is `true`), returning an actionable error advising `ai build` or `ai rebuild`.
pub fn ensure_docker_image_ready(image: &str, require_net_init: bool) -> Result<()> {
    ensure_docker_image_ready_with_config(image, require_net_init, None)
}

/// Verifies that `image` exists locally in Docker, returning an actionable error advising
/// the user to run `ai build` if it is missing.
pub fn ensure_docker_image_exists(image: &str) -> Result<()> {
    ensure_docker_image_ready(image, false)
}

/// Runs `ai build` or `ai rebuild`.
///
/// When `force_rebuild` is `false` and the `"isolate"` image already exists, skips rebuilding
/// and advises the user to run `ai rebuild`. When `force_rebuild` is `true`, forcibly rebuilds
/// with `--no-cache --pull`.
pub fn run_image_build(
    ubuntu_version: Option<&str>,
    force_rebuild: bool,
    dry_run: bool,
) -> Result<()> {
    let plan = plan_image_build(ubuntu_version, force_rebuild)?;
    let host_cache_dir = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .map(|home| default_cache_dir(&home));

    if dry_run {
        if let Some(ref cache_dir) = host_cache_dir {
            println!("# Host download cache: {}", cache_dir.display());
        }
        println!("{}", plan.format_shell_command());
        println!();
        print!("{}", plan.dockerfile);
        return Ok(());
    }

    if !force_rebuild && check_docker_image_exists(&plan.image_tag)? == ImagePresence::Present {
        println!(
            "Docker image '{}' already exists. Run 'ai rebuild' to forcibly rebuild it.",
            plan.image_tag
        );
        return Ok(());
    }

    let (plan, _cache_server) = match host_cache_dir {
        Some(ref cache_dir) => {
            let server = BuildCacheServer::start(cache_dir)?;
            eprintln!("Using host build download cache at '{}'", cache_dir.display());
            let plan = plan.with_build_cache(server.url(), server.token());
            (plan, Some(server))
        }
        None => (plan, None),
    };

    plan.execute()
}
