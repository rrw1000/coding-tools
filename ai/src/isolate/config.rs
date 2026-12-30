use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Container runtime backend used to isolate commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Docker,
    Bwrap,
}

/// Target tool accepted by `ai config show <tgt>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ConfigTarget {
    Shell,
    Agy,
    Pi,
}

impl ConfigTarget {
    /// Returns the default `commands:` YAML stanza for this tool, sourced from the exact
    /// same text used to build [`DEFAULT_CONFIG_YAML`].
    pub const fn default_stanza(self) -> &'static str {
        match self {
            Self::Shell => DEFAULT_SHELL_STANZA_YAML,
            Self::Agy => DEFAULT_AGY_STANZA_YAML,
            Self::Pi => DEFAULT_PI_STANZA_YAML,
        }
    }
}

/// Recognized isolated tool / coding agent command name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolName {
    Agy,
    Pi,
    Other,
}

impl ToolName {
    /// Classifies a configured command name into a [`ToolName`].
    pub fn from_command(cmd_name: &str) -> Self {
        match cmd_name {
            "agy" => Self::Agy,
            "pi" => Self::Pi,
            _ => Self::Other,
        }
    }

    /// Returns `true` when this tool is a supported AI coding agent (`agy` or `pi`).
    pub fn is_agent(self) -> bool {
        matches!(self, Self::Agy | Self::Pi)
    }

    /// Default `writable_home` setting when omitted in `isolate.yaml`.
    pub fn default_writable_home(self) -> bool {
        self.is_agent()
    }

    /// Default `mount_host_bin` setting for Docker when omitted in `isolate.yaml`.
    pub fn default_mount_host_bin(self) -> bool {
        !matches!(self, Self::Pi)
    }

    /// Canonical CLI command string for built-in agent tools, or `None` for [`ToolName::Other`].
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Agy => Some("agy"),
            Self::Pi => Some("pi"),
            Self::Other => None,
        }
    }
}

/// How the target working directory is exposed inside the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirAccess {
    #[default]
    ReadWrite,
    ReadOnly,
    None,
}

/// Default public DNS servers configured for Docker containers when local network access is blocked.
pub const DEFAULT_DOCKER_DNS: &[&str] = &["1.1.1.1", "8.8.8.8"];

/// Default `/dev/shm` size for Docker containers so headless Chromium renders complex pages reliably.
pub const DEFAULT_DOCKER_SHM_SIZE: &str = "512m";

/// Global defaults for the Docker backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerConfig {
    pub image: String,
    pub network: Option<String>,
    /// DNS servers passed to `docker run --dns` when local network access is blocked.
    pub dns: Vec<String>,
    /// Optional `/dev/shm` size passed to `docker run --shm-size` (default: `"512m"`).
    pub shm_size: Option<String>,
    /// Automatically pass `/dev/kvm` into Docker containers when accessible on the host so the
    /// Android emulator runs with hardware KVM acceleration (default: `true`).
    pub enable_kvm: bool,
    /// Block outbound access from the container to the host machine and local/private networks,
    /// allowing only public internet connections.
    pub block_local_network: bool,
    pub cap_drop_all: bool,
    pub no_new_privileges: bool,
    pub read_only_rootfs: bool,
    pub extra_args: Vec<String>,
}

/// Default Docker image name built by `ai build` and used by `ai isolate`, `ai agent`, `ai swarm`, and `ai review`.
pub const DEFAULT_ISOLATE_IMAGE: &str = "isolate";

/// Default Ubuntu base image version used by `ai build` / `ai rebuild`.
pub const DEFAULT_UBUNTU_VERSION: &str = "26.04";

/// Formats an Ubuntu Docker image reference from a version/tag (e.g. `"26.04"` -> `"ubuntu:26.04"`).
pub fn ubuntu_image(version: &str) -> Result<String> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Ubuntu version cannot be empty");
    }
    if let Some(tag) = trimmed.strip_prefix("ubuntu:") {
        if tag.is_empty() {
            anyhow::bail!("Ubuntu version cannot be empty");
        }
        Ok(trimmed.to_string())
    } else {
        Ok(format!("ubuntu:{trimmed}"))
    }
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_ISOLATE_IMAGE.to_string(),
            network: None,
            dns: DEFAULT_DOCKER_DNS.iter().map(|s| (*s).to_string()).collect(),
            shm_size: Some(DEFAULT_DOCKER_SHM_SIZE.to_string()),
            enable_kvm: true,
            block_local_network: true,
            cap_drop_all: true,
            no_new_privileges: true,
            read_only_rootfs: false,
            extra_args: Vec::new(),
        }
    }
}

/// Per-command overrides for the Docker backend.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerOverrides {
    pub image: Option<String>,
    pub network: Option<String>,
    pub dns: Option<Vec<String>>,
    pub shm_size: Option<String>,
    pub enable_kvm: Option<bool>,
    pub block_local_network: Option<bool>,
    pub cap_drop_all: Option<bool>,
    pub no_new_privileges: Option<bool>,
    pub read_only_rootfs: Option<bool>,
    pub extra_args: Vec<String>,
}

impl DockerConfig {
    /// Returns an effective Docker configuration with per-command overrides applied.
    pub fn with_overrides(&self, overrides: Option<&DockerOverrides>) -> Self {
        let Some(ov) = overrides else {
            return self.clone();
        };
        let mut extra_args = self.extra_args.clone();
        extra_args.extend(ov.extra_args.iter().cloned());
        Self {
            image: ov.image.clone().unwrap_or_else(|| self.image.clone()),
            network: ov.network.clone().or_else(|| self.network.clone()),
            dns: ov.dns.clone().unwrap_or_else(|| self.dns.clone()),
            shm_size: ov.shm_size.clone().or_else(|| self.shm_size.clone()),
            enable_kvm: ov.enable_kvm.unwrap_or(self.enable_kvm),
            block_local_network: ov
                .block_local_network
                .unwrap_or(self.block_local_network),
            cap_drop_all: ov.cap_drop_all.unwrap_or(self.cap_drop_all),
            no_new_privileges: ov.no_new_privileges.unwrap_or(self.no_new_privileges),
            read_only_rootfs: ov.read_only_rootfs.unwrap_or(self.read_only_rootfs),
            extra_args,
        }
    }
}

/// Global defaults for the Bubblewrap (`bwrap`) backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BwrapConfig {
    pub share_net: bool,
    pub extra_args: Vec<String>,
}

impl Default for BwrapConfig {
    fn default() -> Self {
        Self {
            share_net: true,
            extra_args: Vec::new(),
        }
    }
}

/// Per-command overrides for the Bubblewrap backend.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BwrapOverrides {
    pub share_net: Option<bool>,
    pub extra_args: Vec<String>,
}

impl BwrapConfig {
    /// Returns an effective Bubblewrap configuration with per-command overrides applied.
    pub fn with_overrides(&self, overrides: Option<&BwrapOverrides>) -> Self {
        let Some(ov) = overrides else {
            return self.clone();
        };
        let mut extra_args = self.extra_args.clone();
        extra_args.extend(ov.extra_args.iter().cloned());
        Self {
            share_net: ov.share_net.unwrap_or(self.share_net),
            extra_args,
        }
    }
}

/// Additional bind mount or startup-copy specification for a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountConfig {
    pub source: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub readonly: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub create_if_missing: bool,
    /// Copy `source` into `target` inside the container at startup (mounted read-only from host)
    /// instead of bind-mounting directly.
    #[serde(default)]
    pub copy: bool,
}

/// Configuration for a single isolated command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandConfig {
    pub bin: String,
    #[serde(default)]
    pub container_bin: Option<String>,
    #[serde(default)]
    pub backend: Option<BackendKind>,
    #[serde(default)]
    pub docker: Option<DockerOverrides>,
    #[serde(default)]
    pub bwrap: Option<BwrapOverrides>,
    #[serde(default)]
    pub workdir_access: WorkdirAccess,
    /// Mount an ephemeral writable tmpfs at `$HOME` inside the container.
    /// Defaults to `true` for `agy` and `pi`, and `false` for other commands when omitted.
    #[serde(default)]
    pub writable_home: Option<bool>,
    /// Whether to bind-mount the host `bin` binary into Docker containers.
    /// Defaults to `false` for `pi` (which is pre-installed in the `isolate` Docker image
    /// alongside its Node.js runtime and dependencies) and `true` for other commands.
    #[serde(default)]
    pub mount_host_bin: Option<bool>,
    #[serde(default)]
    pub mounts: Vec<MountConfig>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub passthrough_env: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
}

/// Top-level `~/.config/ai/isolate.yaml` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend: BackendKind,
    pub docker: DockerConfig,
    pub bwrap: BwrapConfig,
    pub commands: BTreeMap<String, CommandConfig>,
    /// Path to the configuration file from which this [`Config`] was loaded, if any.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: BackendKind::Docker,
            docker: DockerConfig::default(),
            bwrap: BwrapConfig::default(),
            commands: BTreeMap::new(),
            source_path: None,
        }
    }
}

impl Config {
    /// Returns the display path of the configuration file actually read, or `"isolate.yaml"`
    /// when this [`Config`] was constructed in memory without a file path.
    pub fn source_display(&self) -> String {
        match &self.source_path {
            Some(path) => path.display().to_string(),
            None => "isolate.yaml".to_string(),
        }
    }
}

macro_rules! default_config_header_yaml {
    () => {
        r#"backend: docker

docker:
  image: isolate
  block_local_network: true
  shm_size: 512m
  enable_kvm: true
  dns:
    - 1.1.1.1
    - 8.8.8.8
  cap_drop_all: true
  no_new_privileges: true
  read_only_rootfs: false

bwrap:
  share_net: true

commands:
"#
    };
}

macro_rules! default_agy_stanza_yaml {
    () => {
        r#"  agy:
    bin: ~/.local/bin/agy
    workdir_access: read_write
    writable_home: true
    mounts:
      - source: ~/.gemini/config
        target: ~/.gemini/config
        copy: true
        optional: true
      - source: ~/.gemini/antigravity-cli
        target: ~/.gemini/antigravity-cli
        copy: true
        optional: true
      - source: ~/.config/antigravity
        target: ~/.config/antigravity
        copy: true
        optional: true
      - source: ~/.config/gcloud/application_default_credentials.json
        target: ~/.config/gcloud/application_default_credentials.json
        copy: true
        optional: true
      - source: /etc/ssl/certs/ca-certificates.crt
        target: /etc/ssl/certs/ca-certificates.crt
        readonly: true
        optional: true
    passthrough_env:
      - TERM
      - COLORTERM
      - LANG
      - LC_ALL
      - GEMINI_API_KEY
      - GOOGLE_API_KEY
      - AGY_ADC_AUTH
      - AGY_UNIFIED_LOGIN
      - GOOGLE_CLOUD_PROJECT
      - GOOGLE_CLOUD_QUOTA_PROJECT
      - GOOGLE_APPLICATION_CREDENTIALS
"#
    };
}

macro_rules! default_pi_stanza_yaml {
    () => {
        r#"  pi:
    bin: pi
    container_bin: /usr/local/bin/pi
    mount_host_bin: false
    workdir_access: read_write
    writable_home: true
    mounts:
      - source: ~/.pi/agent
        target: ~/.pi/agent
        copy: true
        optional: true
      - source: ~/.config/gcloud/application_default_credentials.json
        target: ~/.config/gcloud/application_default_credentials.json
        copy: true
        optional: true
      - source: /etc/ssl/certs/ca-certificates.crt
        target: /etc/ssl/certs/ca-certificates.crt
        readonly: true
        optional: true
    passthrough_env:
      - TERM
      - COLORTERM
      - LANG
      - LC_ALL
      - ANTHROPIC_API_KEY
      - ANTHROPIC_OAUTH_TOKEN
      - OPENAI_API_KEY
      - GEMINI_API_KEY
      - GOOGLE_API_KEY
      - OPENROUTER_API_KEY
      - GROQ_API_KEY
      - MISTRAL_API_KEY
      - XAI_API_KEY
      - DEEPSEEK_API_KEY
      - CEREBRAS_API_KEY
      - AZURE_OPENAI_API_KEY
      - AZURE_OPENAI_ENDPOINT
      - AWS_ACCESS_KEY_ID
      - AWS_SECRET_ACCESS_KEY
      - AWS_SESSION_TOKEN
      - AWS_REGION
      - AWS_DEFAULT_REGION
      - AWS_PROFILE
      - GOOGLE_CLOUD_PROJECT
      - GOOGLE_CLOUD_LOCATION
      - GOOGLE_APPLICATION_CREDENTIALS
      - PI_CODING_AGENT_DIR
"#
    };
}

macro_rules! default_shell_stanza_yaml {
    () => {
        r#"  bash:
    bin: /bin/bash
    workdir_access: read_write
    mounts:
      - source: ~/.gemini/antigravity-cli
        target: ~/.gemini/antigravity-cli
        readonly: false
        create_if_missing: true
      - source: ~/.config/antigravity
        target: ~/.config/antigravity
        readonly: false
        create_if_missing: true
      - source: /etc/ssl/certs/ca-certificates.crt
        target: /etc/ssl/certs/ca-certificates.crt
        readonly: true
        optional: true
    passthrough_env:
      - TERM
      - COLORTERM
      - LANG
      - LC_ALL
"#
    };
}

/// Default `commands:` YAML stanza for `agy`.
pub const DEFAULT_AGY_STANZA_YAML: &str = default_agy_stanza_yaml!();

/// Default `commands:` YAML stanza for `pi`.
pub const DEFAULT_PI_STANZA_YAML: &str = default_pi_stanza_yaml!();

/// Default `commands:` YAML stanza for the shell (`bash`).
pub const DEFAULT_SHELL_STANZA_YAML: &str = default_shell_stanza_yaml!();

/// Default YAML configuration written on first start when no config file exists.
pub const DEFAULT_CONFIG_YAML: &str = concat!(
    default_config_header_yaml!(),
    default_agy_stanza_yaml!(),
    default_pi_stanza_yaml!(),
    default_shell_stanza_yaml!(),
);

/// Returns the default configuration file path (`~/.config/ai/isolate.yaml`).
pub fn default_config_path(home: &Path) -> PathBuf {
    home.join(".config").join("ai").join("isolate.yaml")
}

/// Returns the default host download cache directory (`~/.cache/ai`) used by `ai build` / `ai rebuild`.
pub fn default_cache_dir(home: &Path) -> PathBuf {
    home.join(".cache").join("ai")
}

/// Ensures a default configuration file exists at `path`, writing `DEFAULT_CONFIG_YAML`
/// if `path` does not yet exist. Returns `true` if a new file was created.
pub fn ensure_default_config(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory '{}'", parent.display())
            })?;
        }
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(DEFAULT_CONFIG_YAML.as_bytes()).with_context(|| {
                format!(
                    "failed to write default isolate config at '{}'",
                    path.display()
                )
            })?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| {
            format!(
                "failed to create default isolate config at '{}'",
                path.display()
            )
        }),
    }
}

/// Loads and parses the YAML configuration from `path`.
pub fn load_config(path: &Path) -> Result<Config> {
    let raw = fs::read_to_string(path).with_context(|| {
        format!(
            "failed to read isolate config at '{}' (create it to configure commands)",
            path.display()
        )
    })?;
    let mut cfg: Config = serde_yaml::from_str(&raw)
        .with_context(|| format!("failed to parse YAML config at '{}'", path.display()))?;
    cfg.source_path = Some(path.to_path_buf());
    Ok(cfg)
}

/// Expands leading `~` or `~/` using `home`.
pub fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

/// Expands `${VAR}` and `${VAR:-default}` references in `raw`.
///
/// If `raw` is a standalone `${VAR}` (without a `:-default`) and `VAR` is unset,
/// returns `None` so callers can omit unset passthrough variables cleanly.
pub fn expand_env_template<F>(raw: &str, lookup: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(inner) = raw.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        if !inner.contains("${") && !inner.contains("}") && !inner.contains(":-") {
            return lookup(inner);
        }
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let expr = &after_open[..end];
        if let Some((var, default_val)) = expr.split_once(":-") {
            match lookup(var) {
                Some(val) if !val.is_empty() => out.push_str(&val),
                _ => out.push_str(default_val),
            }
        } else if let Some(val) = lookup(expr) {
            out.push_str(&val);
        }
        rest = &after_open[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// Resolves a configured command binary path on the host.
pub fn resolve_host_binary(bin: &str, home: &Path, path_env: Option<&OsStr>) -> Result<PathBuf> {
    let expanded = expand_tilde(bin, home);
    let candidate = if bin.contains('/') || expanded.is_absolute() {
        expanded
    } else {
        let search_paths = path_env.map(env::split_paths).into_iter().flatten();
        let mut found = None;
        for dir in search_paths {
            let p = dir.join(&expanded);
            if p.is_file() {
                found = Some(p);
                break;
            }
        }
        found.with_context(|| format!("could not find binary '{}' in PATH", bin))?
    };

    if !candidate.exists() {
        anyhow::bail!("configured binary '{}' does not exist", candidate.display());
    }
    if candidate.is_dir() {
        anyhow::bail!(
            "configured binary '{}' is a directory, not an executable",
            candidate.display()
        );
    }

    fs::canonicalize(&candidate)
        .with_context(|| format!("failed to canonicalize binary '{}'", candidate.display()))
}
