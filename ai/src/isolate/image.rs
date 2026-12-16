use crate::isolate::config::{ubuntu_image, DEFAULT_ISOLATE_IMAGE, DEFAULT_UBUNTU_VERSION};
use crate::isolate::runner::shell_escape;
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Path inside the `isolate` Docker image where the network firewall init helper is installed.
pub const ISOLATE_NET_INIT_PATH: &str = "/usr/local/sbin/isolate-net-init";

/// Docker image label set on `isolate` images that include `ISOLATE_NET_INIT_PATH`.
pub const ISOLATE_NET_INIT_LABEL: &str = "ai.isolate.net_init";

/// POSIX shell init script baked into the `isolate` Docker image.
///
/// Configures outbound firewall rules inside the container's network namespace to block
/// access to the host machine and all local/private/link-local/multicast networks while
/// allowing public internet connections, then drops all privileges and capabilities via
/// `setpriv` before `exec`ing the target command. Fails closed if firewall setup fails.
pub const ISOLATE_NET_INIT_SCRIPT: &str = r#"#!/bin/sh
set -eu

if [ "$#" -lt 4 ]; then
    echo "isolate-net-init: usage: isolate-net-init <uid> <gid> [--block-ip <ip> ...] -- <cmd> [args...]" >&2
    exit 1
fi

target_uid="$1"
target_gid="$2"
shift 2

extra_v4=""
extra_v6=""

while [ "$#" -gt 0 ]; do
    case "$1" in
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

exec setpriv --reuid="$target_uid" --regid="$target_gid" --clear-groups --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs -- "$@"
"#;

/// Result of inspecting a Docker image in the local daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImagePresence {
    /// Image exists and satisfies any requested capability checks.
    Present,
    /// Image exists, but lacks `isolate-net-init` support.
    OutdatedNetInit,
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
/// installing up-to-date Node.js, Bun, Rust toolchains, and the local-network firewall init helper.
pub fn generate_dockerfile(ubuntu_base_image: &str) -> String {
    let net_init_install =
        format_dockerfile_printf_script(ISOLATE_NET_INIT_SCRIPT, ISOLATE_NET_INIT_PATH);

    format!(
        r#"FROM {ubuntu_base_image}

LABEL {ISOLATE_NET_INIT_LABEL}="1"

ENV DEBIAN_FRONTEND=noninteractive
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    BUN_INSTALL=/usr/local/bun \
    PATH=/usr/local/cargo/bin:/usr/local/bun/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        curl \
        git \
        gnupg \
        iproute2 \
        iptables \
        libssl-dev \
        nftables \
        pkg-config \
        unzip \
        xz-utils \
    && rm -rf /var/lib/apt/lists/*

# Install latest Node.js (node, npm, npx, corepack)
RUN arch="$(dpkg --print-architecture)" \
    && case "$arch" in \
         amd64) node_arch="x64" ;; \
         arm64) node_arch="arm64" ;; \
         *) echo "Unsupported architecture for Node.js: $arch" >&2; exit 1 ;; \
       esac \
    && node_tarball="$(curl -fsSL https://nodejs.org/dist/latest/SHASUMS256.txt | grep -oE "node-v[0-9]+\.[0-9]+\.[0-9]+-linux-${{node_arch}}\.tar\.xz" | head -n 1)" \
    && test -n "$node_tarball" \
    && curl -fsSL "https://nodejs.org/dist/latest/${{node_tarball}}" | tar -xJ --no-same-owner --strip-components=1 -C /usr/local \
    && node --version \
    && npm --version

# Install latest Bun (bun, bunx)
RUN curl -fsSL https://bun.sh/install | bash \
    && chmod -R a+rX /usr/local/bun \
    && bun --version

# Install latest stable Rust toolchain (rustc, cargo, rustfmt, clippy)
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile default \
    && chmod -R a+rX /usr/local/rustup \
    && chmod -R a+rwX /usr/local/cargo \
    && rustc --version \
    && cargo --version \
    && rustfmt --version \
    && cargo clippy --version

# Install network-isolation init helper (blocks local/private networks, then drops privileges via setpriv)
{net_init_install}"#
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
/// When `require_net_init` is `true`, inspects JSON output from `docker image inspect`
/// to verify the image carries `ISOLATE_NET_INIT_LABEL`.
pub fn inspect_docker_image(image: &str, require_net_init: bool) -> Result<ImagePresence> {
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
        if require_net_init {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let trimmed = stdout.trim();
            if trimmed.starts_with('[') && !trimmed.contains(ISOLATE_NET_INIT_LABEL) {
                return Ok(ImagePresence::OutdatedNetInit);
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

/// Checks whether `image` exists in the local Docker daemon.
pub fn check_docker_image_exists(image: &str) -> Result<ImagePresence> {
    inspect_docker_image(image, false)
}

fn is_default_isolate_image(image: &str) -> bool {
    image == DEFAULT_ISOLATE_IMAGE || image == format!("{DEFAULT_ISOLATE_IMAGE}:latest")
}

/// Verifies that `image` exists locally in Docker (and supports local-network isolation when
/// `require_net_init` is `true`), returning an actionable error advising `ai build`, `ai rebuild`,
/// or deleting an outdated config file at `config_path` (without deleting it).
pub fn ensure_docker_image_ready_with_config(
    image: &str,
    require_net_init: bool,
    config_path: Option<&Path>,
) -> Result<()> {
    match inspect_docker_image(image, require_net_init)? {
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
        ImagePresence::Missing => {
            if is_default_isolate_image(image) {
                bail!(
                    "Docker image '{}' does not exist. Run 'ai build' to build it first.",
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

    if dry_run {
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

    plan.execute()
}
