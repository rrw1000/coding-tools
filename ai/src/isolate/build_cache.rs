use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

/// Docker `--build-arg` name carrying the host build-cache HTTP base URL.
pub const AI_BUILD_CACHE_URL_ARG: &str = "AI_BUILD_CACHE_URL";

/// Docker `--build-arg` name carrying the per-build authentication token for the host cache server.
pub const AI_BUILD_CACHE_TOKEN_ARG: &str = "AI_BUILD_CACHE_TOKEN";

/// Temporary path inside the Docker build container where the POSIX `sh` cache helper is staged.
pub const AI_BUILD_CACHE_HELPER_PATH: &str = "/tmp/.ai-build-cache.sh";

/// POSIX shell helper sourced by Dockerfile `RUN` steps to read and populate `~/.cache/ai` on the
/// host via [`BuildCacheServer`]. All cache operations fail open (skipping cache on miss or when
/// `AI_BUILD_CACHE_URL` is unset) so the Dockerfile also works standalone without the cache server.
pub const AI_BUILD_CACHE_HELPER_SCRIPT: &str = r#"#!/bin/sh
# Host build-download cache helper for `ai build` / `ai rebuild`.
# Requires AI_BUILD_CACHE_URL and AI_BUILD_CACHE_TOKEN (no-op when unset).

ai_cache_has() {
    [ -n "${AI_BUILD_CACHE_URL:-}" ] || return 1
    curl -fsSI --connect-timeout 2 \
        -H "X-AI-Cache-Token: ${AI_BUILD_CACHE_TOKEN:-}" \
        "${AI_BUILD_CACHE_URL}/cache/$1" >/dev/null 2>&1
}

ai_cache_get() {
    [ -n "${AI_BUILD_CACHE_URL:-}" ] || return 1
    _ai_key="$1"
    _ai_dest="$2"
    if [ "$_ai_dest" = "-" ]; then
        curl -fsS --connect-timeout 2 \
            -H "X-AI-Cache-Token: ${AI_BUILD_CACHE_TOKEN:-}" \
            "${AI_BUILD_CACHE_URL}/cache/${_ai_key}"
    else
        curl -fsS --connect-timeout 2 \
            -H "X-AI-Cache-Token: ${AI_BUILD_CACHE_TOKEN:-}" \
            "${AI_BUILD_CACHE_URL}/cache/${_ai_key}" -o "$_ai_dest"
    fi
}

ai_cache_put() {
    [ -n "${AI_BUILD_CACHE_URL:-}" ] || return 0
    _ai_key="$1"
    _ai_src="$2"
    if [ "$_ai_src" = "-" ]; then
        curl -fsS --connect-timeout 2 -X PUT -H "Expect:" \
            -H "X-AI-Cache-Token: ${AI_BUILD_CACHE_TOKEN:-}" \
            -T - "${AI_BUILD_CACHE_URL}/cache/${_ai_key}" >/dev/null 2>&1 || true
    else
        curl -fsS --connect-timeout 2 -X PUT -H "Expect:" \
            -H "X-AI-Cache-Token: ${AI_BUILD_CACHE_TOKEN:-}" \
            -T "$_ai_src" "${AI_BUILD_CACHE_URL}/cache/${_ai_key}" >/dev/null 2>&1 || true
    fi
}

ai_cache_extract() {
    _ai_key="$1"
    _ai_dest="$2"
    ai_cache_has "$_ai_key" || return 1
    mkdir -p "$_ai_dest"
    ai_cache_get "$_ai_key" - | tar -xf - -C "$_ai_dest"
}

ai_cache_store_dir() {
    [ -n "${AI_BUILD_CACHE_URL:-}" ] || return 0
    _ai_key="$1"
    _ai_src="$2"
    tar -cf - -C "$_ai_src" . | ai_cache_put "$_ai_key" -
}

ai_cache_apt_key() {
    _ai_codename="$(. /etc/os-release 2>/dev/null && printf '%s' "${VERSION_CODENAME:-ubuntu}")"
    _ai_arch="$(dpkg --print-architecture)"
    printf 'apt/debs-%s-%s.tar' "${_ai_codename:-ubuntu}" "$_ai_arch"
}

ai_cache_apt_restore() {
    mkdir -p /var/cache/apt/archives
    _ai_key="$(ai_cache_apt_key)"
    if ai_cache_extract "$_ai_key" /var/cache/apt/archives; then
        echo "Restored APT package cache from host (${_ai_key})"
    fi
}

ai_cache_apt_save() {
    [ -n "${AI_BUILD_CACHE_URL:-}" ] || return 0
    _ai_key="$(ai_cache_apt_key)"
    _ai_before="$1"
    _ai_after="$(find /var/cache/apt/archives -maxdepth 1 -name '*.deb' 2>/dev/null | wc -l)"
    if [ "$_ai_after" -gt 0 ] && { ! ai_cache_has "$_ai_key" || [ "$_ai_after" -gt "$_ai_before" ]; }; then
        (cd /var/cache/apt/archives && find . -maxdepth 1 -name '*.deb' -printf '%f\n' | tar -cf - -T -) \
            | ai_cache_put "$_ai_key" -
    fi
}

ai_cache_npm_key() {
    printf 'npm/cache-%s.tar' "$(dpkg --print-architecture)"
}

ai_cache_npm_restore() {
    mkdir -p /tmp/npm-cache
    _ai_key="$(ai_cache_npm_key)"
    if ai_cache_extract "$_ai_key" /tmp/npm-cache; then
        echo "Restored npm package cache from host (${_ai_key})"
    fi
}

ai_cache_npm_save() {
    [ -n "${AI_BUILD_CACHE_URL:-}" ] || return 0
    _ai_key="$(ai_cache_npm_key)"
    _ai_before="$1"
    _ai_after="$(find /tmp/npm-cache -type f 2>/dev/null | wc -l)"
    if [ "$_ai_after" -gt 0 ] && { ! ai_cache_has "$_ai_key" || [ "$_ai_after" -gt "$_ai_before" ]; }; then
        ai_cache_store_dir "$_ai_key" /tmp/npm-cache
    fi
}
"#;

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Validates a relative build-cache key (e.g. `android/sdk-api35-x86_64.tar`) to prevent
/// path traversal and ensure every stored file stays strictly under the cache root.
pub fn validate_cache_key(key: &str) -> Result<PathBuf> {
    if key.is_empty() {
        bail!("cache key cannot be empty");
    }
    if key.starts_with('/') || key.ends_with('/') || key.contains('\\') {
        bail!("invalid cache key '{key}'");
    }
    let mut rel = PathBuf::new();
    for seg in key.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            bail!("invalid path segment in cache key '{key}'");
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        {
            bail!("invalid character in cache key '{key}'");
        }
        rel.push(seg);
    }
    Ok(rel)
}

fn generate_cache_token() -> String {
    let mut bytes = [0u8; 16];
    let read_ok = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !read_ok {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
        let mixed = nanos ^ (pid << 64) ^ (seq << 32);
        bytes = mixed.to_le_bytes();
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Ephemeral localhost HTTP/1.1 streaming cache server backed by a host directory (typically
/// `~/.cache/ai`), used during `ai build` / `ai rebuild` so downloaded SDKs, toolchains,
/// browsers, and packages persist on the host across rebuilds.
pub struct BuildCacheServer {
    cache_dir: PathBuf,
    addr: SocketAddr,
    url: String,
    token: String,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl BuildCacheServer {
    /// Creates `cache_dir` if necessary and starts listening on `127.0.0.1:0`.
    pub fn start(cache_dir: &Path) -> Result<Self> {
        fs::create_dir_all(cache_dir).with_context(|| {
            format!(
                "failed to create build cache directory '{}'",
                cache_dir.display()
            )
        })?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .context("failed to bind local build cache HTTP server on 127.0.0.1")?;
        let addr = listener
            .local_addr()
            .context("failed to determine build cache server listen address")?;
        let url = format!("http://{addr}");
        let token = generate_cache_token();
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_cache_dir = cache_dir.to_path_buf();
        let thread_token = token.clone();
        let thread_shutdown = Arc::clone(&shutdown);

        let accept_thread = thread::Builder::new()
            .name("ai-build-cache".to_string())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if thread_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    let root = thread_cache_dir.clone();
                    let tok = thread_token.clone();
                    let _ = thread::spawn(move || {
                        let _ = handle_connection(stream, &root, &tok);
                    });
                }
            })
            .context("failed to spawn build cache server thread")?;

        Ok(Self {
            cache_dir: cache_dir.to_path_buf(),
            addr,
            url,
            token,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// Base HTTP URL of the cache server (e.g. `http://127.0.0.1:43210`).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Per-build secret token required in the `X-AI-Cache-Token` request header.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Host directory backing this cache server.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }
}

impl Drop for BuildCacheServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn send_simple_response(
    writer: &mut TcpStream,
    status: &str,
    content_length: u64,
) -> io::Result<()> {
    write!(
        writer,
        "HTTP/1.1 {status}\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
    )?;
    writer.flush()
}

fn handle_connection(stream: TcpStream, cache_root: &Path, expected_token: &str) -> Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.trim_end_matches(['\r', '\n']).split_whitespace().collect();
    if parts.len() < 2 {
        let _ = send_simple_response(&mut writer, "400 Bad Request", 0);
        return Ok(());
    }
    let method = parts[0];
    let target = parts[1];

    let mut provided_token: Option<String> = None;
    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    let mut expect_continue = false;

    for _ in 0..128 {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val = value.trim();
            match name_lower.as_str() {
                "x-ai-cache-token" => provided_token = Some(val.to_string()),
                "content-length" => {
                    if let Ok(parsed) = val.parse::<u64>() {
                        content_length = Some(parsed);
                    }
                }
                "transfer-encoding" => {
                    if val.to_ascii_lowercase().contains("chunked") {
                        is_chunked = true;
                    }
                }
                "expect" => {
                    if val.to_ascii_lowercase().contains("100-continue") {
                        expect_continue = true;
                    }
                }
                _ => {}
            }
        }
    }

    if provided_token.as_deref() != Some(expected_token) {
        let _ = send_simple_response(&mut writer, "403 Forbidden", 0);
        return Ok(());
    }

    let Some(raw_key) = target.strip_prefix("/cache/") else {
        let _ = send_simple_response(&mut writer, "404 Not Found", 0);
        return Ok(());
    };
    let Ok(rel_path) = validate_cache_key(raw_key) else {
        let _ = send_simple_response(&mut writer, "400 Bad Request", 0);
        return Ok(());
    };
    let full_path = cache_root.join(&rel_path);

    match method {
        "HEAD" => match fs::metadata(&full_path) {
            Ok(meta) if meta.is_file() => {
                let _ = send_simple_response(&mut writer, "200 OK", meta.len());
            }
            _ => {
                let _ = send_simple_response(&mut writer, "404 Not Found", 0);
            }
        },
        "GET" => match File::open(&full_path) {
            Ok(mut file) => {
                let meta = file.metadata()?;
                if !meta.is_file() {
                    let _ = send_simple_response(&mut writer, "404 Not Found", 0);
                    return Ok(());
                }
                write!(
                    writer,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    meta.len()
                )?;
                let _ = io::copy(&mut file, &mut writer);
                let _ = writer.flush();
            }
            Err(_) => {
                let _ = send_simple_response(&mut writer, "404 Not Found", 0);
            }
        },
        "PUT" => {
            if expect_continue {
                writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
                writer.flush()?;
            }
            if let Some(parent) = full_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let file_name = full_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("entry");
            let tmp_path = full_path.with_file_name(format!(
                ".tmp-{}-{seq}-{file_name}",
                std::process::id()
            ));

            let write_result = (|| -> Result<u64> {
                let mut tmp_file = File::create(&tmp_path)?;
                let total_bytes = if is_chunked {
                    copy_chunked_body(&mut reader, &mut tmp_file)?
                } else if let Some(len) = content_length {
                    let copied = io::copy(&mut reader.by_ref().take(len), &mut tmp_file)?;
                    if copied != len {
                        bail!("truncated PUT body: expected {len} bytes, got {copied}");
                    }
                    copied
                } else {
                    io::copy(&mut reader, &mut tmp_file)?
                };
                tmp_file.flush()?;
                Ok(total_bytes)
            })();

            match write_result {
                Ok(0) => {
                    let _ = fs::remove_file(&tmp_path);
                    let _ = send_simple_response(&mut writer, "400 Bad Request", 0);
                }
                Ok(_) => {
                    if let Err(err) = fs::rename(&tmp_path, &full_path) {
                        let _ = fs::remove_file(&tmp_path);
                        let _ = send_simple_response(&mut writer, "500 Internal Server Error", 0);
                        return Err(err.into());
                    }
                    let _ = send_simple_response(&mut writer, "200 OK", 0);
                }
                Err(_) => {
                    let _ = fs::remove_file(&tmp_path);
                    let _ = send_simple_response(&mut writer, "400 Bad Request", 0);
                }
            }
        }
        _ => {
            let _ = send_simple_response(&mut writer, "405 Method Not Allowed", 0);
        }
    }

    Ok(())
}

fn copy_chunked_body<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> Result<u64> {
    let mut total: u64 = 0;
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            bail!("unexpected EOF while reading chunk size");
        }
        let hex_part = size_line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = u64::from_str_radix(hex_part, 16)
            .with_context(|| format!("invalid HTTP chunk size '{hex_part}'"))?;
        if chunk_len == 0 {
            // Drain optional trailing headers through the terminating CRLF.
            loop {
                let mut trailer = String::new();
                let tn = reader.read_line(&mut trailer)?;
                if tn == 0 || trailer == "\r\n" || trailer == "\n" {
                    break;
                }
            }
            return Ok(total);
        }
        let copied = io::copy(&mut reader.by_ref().take(chunk_len), writer)?;
        if copied != chunk_len {
            bail!("truncated HTTP chunk: expected {chunk_len} bytes, got {copied}");
        }
        total = total.saturating_add(copied);
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            bail!("missing CRLF after HTTP chunk payload");
        }
    }
}
