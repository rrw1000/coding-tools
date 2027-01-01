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

/// Default host TCP ports forwarded into Docker containers onto container loopback
/// (`127.0.0.1:<port>` / `[::1]:<port>`) so host-local services such as a `llama-cpp`
/// server on port `9931` are accessible from inside isolated containers.
pub const DEFAULT_FORWARD_HOST_PORTS: &[u16] = &[9931];

/// All built-in Linux tools available in the Pi coding agent (`@earendil-works/pi-coding-agent`).
/// (Excludes Windows-only `powershell`, which errors on Linux.)
pub const PI_ALL_LINUX_TOOLS: &[&str] = &[
    "read", "bash", "edit", "write", "grep", "find", "ls",
];

/// Default shell path written to Pi's container `settings.json`.
pub const DEFAULT_PI_SHELL_PATH: &str = "/bin/bash";

/// Pi's `defaultProjectTrust` behavior inside containers (`~/.pi/agent/settings.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PiProjectTrust {
    /// Always trust project-local `.pi/` resources inside the container (default).
    #[default]
    Always,
    /// Prompt interactively (skips project resources in non-interactive print/JSON modes).
    Ask,
    /// Never load project-local `.pi/` resources.
    Never,
}

impl PiProjectTrust {
    /// Canonical JSON string value expected by Pi's `settings.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Ask => "ask",
            Self::Never => "never",
        }
    }
}

/// Permission settings for running the Pi coding agent (`pi`) inside an isolated container.
///
/// Defaults to allowing all built-in Linux tools and all `bash` commands inside the container,
/// with `defaultProjectTrust: "always"` and `shellPath: "/bin/bash"`, written into the
/// container's ephemeral `~/.pi/agent/settings.json` (merged with any existing host settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PiPermissionsConfig {
    /// Enable all built-in Linux tools (`read`, `bash`, `edit`, `write`, `grep`, `find`, `ls`)
    /// in container `settings.json` (`defaultTools`) when `tools` is omitted (default: `true`).
    pub allow_all_tools: bool,
    /// Allow all `bash` commands inside the container by default (unless matched by `deny_commands`).
    /// When `false`, only `bash` commands matching `allow_commands` are permitted (default: `true`).
    pub allow_all_commands: bool,
    /// Optional explicit list of Pi `defaultTools` to enable (overrides `allow_all_tools` when set).
    pub tools: Option<Vec<String>>,
    /// Tool names or glob patterns (`*`) to disable and block (takes precedence over `tools` and `allow_all_tools`).
    pub deny_tools: Vec<String>,
    /// Glob patterns (`*`, `?`) of `bash` commands explicitly allowed when `allow_all_commands: false`.
    pub allow_commands: Vec<String>,
    /// Glob patterns (`*`, `?`) of `bash` commands explicitly denied (always takes precedence over
    /// `allow_all_commands: true` and `allow_commands`).
    pub deny_commands: Vec<String>,
    /// Project trust setting written to `defaultProjectTrust` in container `settings.json` (default: `always`).
    pub default_project_trust: PiProjectTrust,
    /// Shell path written to `shellPath` in container `settings.json` (default: `"/bin/bash"`).
    /// Set to `""` to omit overriding `shellPath`.
    pub shell_path: Option<String>,
    /// Whether to inherit host-installed Pi `packages` and user `extensions` from `~/.pi/agent`
    /// inside containers (default: `false`, so host permission extensions with `"ask"` rules
    /// cannot block headless `ai swarm` / `ai agent` runs with `"ask rule requires UI"` while
    /// Pi's built-in extensions such as `builtin:llama.cpp` and `builtin:mcp` remain enabled).
    pub inherit_host_extensions: bool,
}

impl Default for PiPermissionsConfig {
    fn default() -> Self {
        Self {
            allow_all_tools: true,
            allow_all_commands: true,
            tools: None,
            deny_tools: Vec::new(),
            allow_commands: Vec::new(),
            deny_commands: Vec::new(),
            default_project_trust: PiProjectTrust::Always,
            shell_path: Some(DEFAULT_PI_SHELL_PATH.to_string()),
            inherit_host_extensions: false,
        }
    }
}

/// Per-command overrides for [`PiPermissionsConfig`] under `commands.<name>.permissions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PiPermissionsOverrides {
    pub allow_all_tools: Option<bool>,
    pub allow_all_commands: Option<bool>,
    pub tools: Option<Vec<String>>,
    pub deny_tools: Option<Vec<String>>,
    pub allow_commands: Option<Vec<String>>,
    pub deny_commands: Option<Vec<String>>,
    pub default_project_trust: Option<PiProjectTrust>,
    pub shell_path: Option<String>,
    pub inherit_host_extensions: Option<bool>,
}

impl PiPermissionsConfig {
    /// Returns an effective [`PiPermissionsConfig`] with per-command overrides applied.
    pub fn with_overrides(&self, overrides: Option<&PiPermissionsOverrides>) -> Self {
        let Some(ov) = overrides else {
            return self.clone();
        };
        Self {
            allow_all_tools: ov.allow_all_tools.unwrap_or(self.allow_all_tools),
            allow_all_commands: ov.allow_all_commands.unwrap_or(self.allow_all_commands),
            tools: ov.tools.clone().or_else(|| self.tools.clone()),
            deny_tools: ov
                .deny_tools
                .clone()
                .unwrap_or_else(|| self.deny_tools.clone()),
            allow_commands: ov
                .allow_commands
                .clone()
                .unwrap_or_else(|| self.allow_commands.clone()),
            deny_commands: ov
                .deny_commands
                .clone()
                .unwrap_or_else(|| self.deny_commands.clone()),
            default_project_trust: ov
                .default_project_trust
                .unwrap_or(self.default_project_trust),
            shell_path: ov
                .shell_path
                .clone()
                .or_else(|| self.shell_path.clone()),
            inherit_host_extensions: ov
                .inherit_host_extensions
                .unwrap_or(self.inherit_host_extensions),
        }
    }

    /// Returns `true` when command-level or tool-level enforcement requires staging the
    /// container-side Pi `tool_call` policy extension.
    pub fn requires_policy_extension(&self) -> bool {
        !self.allow_all_commands || !self.deny_commands.is_empty() || !self.deny_tools.is_empty()
    }
}

/// Global defaults for the Pi coding agent (`pi`) in `~/.config/ai/isolate.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PiConfig {
    pub permissions: PiPermissionsConfig,
}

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
    /// Host TCP ports forwarded into Docker containers via a host-side Unix-socket TCP tunnel
    /// so host-local services (such as `llama-cpp` on port `9931`) are reachable at
    /// `localhost:<port>` / `127.0.0.1:<port>` inside containers even when
    /// `block_local_network: true` is enforced (default: `[9931]`).
    pub forward_host_ports: Vec<u16>,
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
            forward_host_ports: DEFAULT_FORWARD_HOST_PORTS.to_vec(),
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
    pub forward_host_ports: Option<Vec<u16>>,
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
            forward_host_ports: ov
                .forward_host_ports
                .clone()
                .unwrap_or_else(|| self.forward_host_ports.clone()),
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
    /// Optional per-command Pi permissions overrides (used for `pi`).
    #[serde(default)]
    pub permissions: Option<PiPermissionsOverrides>,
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

/// Fixed filename for per-directory isolate config overrides (`coding_tools.yaml`).
pub const PROJECT_CONFIG_FILENAME: &str = "coding_tools.yaml";

/// Top-level `~/.config/ai/isolate.yaml` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend: BackendKind,
    pub docker: DockerConfig,
    pub bwrap: BwrapConfig,
    pub pi: PiConfig,
    pub commands: BTreeMap<String, CommandConfig>,
    /// Path to the configuration file from which this [`Config`] was loaded, if any.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    /// Path to the per-directory `coding_tools.yaml` override merged onto this [`Config`], if any.
    #[serde(skip)]
    pub project_override_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: BackendKind::Docker,
            docker: DockerConfig::default(),
            bwrap: BwrapConfig::default(),
            pi: PiConfig::default(),
            commands: BTreeMap::new(),
            source_path: None,
            project_override_path: None,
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

    /// Resolves effective Pi container permissions for `cmd_name` by merging global
    /// `pi.permissions` with any per-command `commands.<cmd_name>.permissions` overrides.
    pub fn effective_pi_permissions(&self, cmd_name: &str) -> PiPermissionsConfig {
        let cmd_overrides = self
            .commands
            .get(cmd_name)
            .and_then(|c| c.permissions.as_ref());
        self.pi.permissions.with_overrides(cmd_overrides)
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
  forward_host_ports:
    - 9931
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
    permissions:
      allow_all_tools: true
      allow_all_commands: true
      default_project_trust: always
      shell_path: /bin/bash
      inherit_host_extensions: false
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
      - LLAMA_BASE_URL
      - LLAMA_API_KEY
      - PI_CODING_AGENT_DIR
"#
    };
}

macro_rules! default_shell_stanza_yaml {
    () => {
        r#"  bash:
    bin: /bin/bash
    container_bin: /bin/bash
    mount_host_bin: false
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

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PiConfigOverlay {
    permissions: Option<PiPermissionsOverrides>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct CommandConfigOverlay {
    bin: Option<String>,
    container_bin: Option<String>,
    backend: Option<BackendKind>,
    docker: Option<DockerOverrides>,
    bwrap: Option<BwrapOverrides>,
    permissions: Option<PiPermissionsOverrides>,
    workdir_access: Option<WorkdirAccess>,
    writable_home: Option<bool>,
    mount_host_bin: Option<bool>,
    mounts: Option<Vec<MountConfig>>,
    env: Option<BTreeMap<String, String>>,
    passthrough_env: Option<Vec<String>>,
    args: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ConfigOverlay {
    backend: Option<BackendKind>,
    docker: Option<DockerOverrides>,
    bwrap: Option<BwrapOverrides>,
    pi: Option<PiConfigOverlay>,
    commands: BTreeMap<String, serde_yaml::Value>,
}

fn extend_unique<T: PartialEq>(target: &mut Vec<T>, additions: Vec<T>) {
    for item in additions {
        if !target.contains(&item) {
            target.push(item);
        }
    }
}

fn merge_opt_unique_vec<T: Clone + PartialEq>(
    base: &Option<Vec<T>>,
    overlay: Option<Vec<T>>,
) -> Option<Vec<T>> {
    match (base, overlay) {
        (Some(b), Some(o)) => {
            let mut merged = b.clone();
            extend_unique(&mut merged, o);
            Some(merged)
        }
        (None, Some(o)) => Some(o),
        (Some(b), None) => Some(b.clone()),
        (None, None) => None,
    }
}

fn merge_docker_config_cumulative(base: &DockerConfig, overlay: DockerOverrides) -> DockerConfig {
    let mut dns = base.dns.clone();
    if let Some(ov_dns) = overlay.dns {
        extend_unique(&mut dns, ov_dns);
    }
    let mut forward_host_ports = base.forward_host_ports.clone();
    if let Some(ov_ports) = overlay.forward_host_ports {
        extend_unique(&mut forward_host_ports, ov_ports);
    }
    let mut extra_args = base.extra_args.clone();
    extra_args.extend(overlay.extra_args);
    DockerConfig {
        image: overlay.image.unwrap_or_else(|| base.image.clone()),
        network: overlay.network.or_else(|| base.network.clone()),
        dns,
        shm_size: overlay.shm_size.or_else(|| base.shm_size.clone()),
        enable_kvm: overlay.enable_kvm.unwrap_or(base.enable_kvm),
        forward_host_ports,
        block_local_network: overlay
            .block_local_network
            .unwrap_or(base.block_local_network),
        cap_drop_all: overlay.cap_drop_all.unwrap_or(base.cap_drop_all),
        no_new_privileges: overlay.no_new_privileges.unwrap_or(base.no_new_privileges),
        read_only_rootfs: overlay.read_only_rootfs.unwrap_or(base.read_only_rootfs),
        extra_args,
    }
}

fn merge_pi_permissions_cumulative(
    base: &PiPermissionsConfig,
    overlay: PiPermissionsOverrides,
) -> PiPermissionsConfig {
    let tools = merge_opt_unique_vec(&base.tools, overlay.tools);
    let mut deny_tools = base.deny_tools.clone();
    if let Some(ov_deny) = overlay.deny_tools {
        extend_unique(&mut deny_tools, ov_deny);
    }
    let mut allow_commands = base.allow_commands.clone();
    if let Some(ov_allow) = overlay.allow_commands {
        extend_unique(&mut allow_commands, ov_allow);
    }
    let mut deny_commands = base.deny_commands.clone();
    if let Some(ov_deny) = overlay.deny_commands {
        extend_unique(&mut deny_commands, ov_deny);
    }
    PiPermissionsConfig {
        allow_all_tools: overlay.allow_all_tools.unwrap_or(base.allow_all_tools),
        allow_all_commands: overlay
            .allow_all_commands
            .unwrap_or(base.allow_all_commands),
        tools,
        deny_tools,
        allow_commands,
        deny_commands,
        default_project_trust: overlay
            .default_project_trust
            .unwrap_or(base.default_project_trust),
        shell_path: overlay.shell_path.or_else(|| base.shell_path.clone()),
        inherit_host_extensions: overlay
            .inherit_host_extensions
            .unwrap_or(base.inherit_host_extensions),
    }
}

fn merge_docker_overrides(
    base: &Option<DockerOverrides>,
    overlay: DockerOverrides,
) -> DockerOverrides {
    let Some(base) = base else {
        return overlay;
    };
    let mut extra_args = base.extra_args.clone();
    extra_args.extend(overlay.extra_args);
    DockerOverrides {
        image: overlay.image.or_else(|| base.image.clone()),
        network: overlay.network.or_else(|| base.network.clone()),
        dns: merge_opt_unique_vec(&base.dns, overlay.dns),
        shm_size: overlay.shm_size.or_else(|| base.shm_size.clone()),
        enable_kvm: overlay.enable_kvm.or(base.enable_kvm),
        forward_host_ports: merge_opt_unique_vec(
            &base.forward_host_ports,
            overlay.forward_host_ports,
        ),
        block_local_network: overlay.block_local_network.or(base.block_local_network),
        cap_drop_all: overlay.cap_drop_all.or(base.cap_drop_all),
        no_new_privileges: overlay.no_new_privileges.or(base.no_new_privileges),
        read_only_rootfs: overlay.read_only_rootfs.or(base.read_only_rootfs),
        extra_args,
    }
}

fn merge_bwrap_overrides(
    base: &Option<BwrapOverrides>,
    overlay: BwrapOverrides,
) -> BwrapOverrides {
    let Some(base) = base else {
        return overlay;
    };
    let mut extra_args = base.extra_args.clone();
    extra_args.extend(overlay.extra_args);
    BwrapOverrides {
        share_net: overlay.share_net.or(base.share_net),
        extra_args,
    }
}

fn merge_pi_permissions_overrides(
    base: &Option<PiPermissionsOverrides>,
    overlay: PiPermissionsOverrides,
) -> PiPermissionsOverrides {
    let Some(base) = base else {
        return overlay;
    };
    PiPermissionsOverrides {
        allow_all_tools: overlay.allow_all_tools.or(base.allow_all_tools),
        allow_all_commands: overlay.allow_all_commands.or(base.allow_all_commands),
        tools: merge_opt_unique_vec(&base.tools, overlay.tools),
        deny_tools: merge_opt_unique_vec(&base.deny_tools, overlay.deny_tools),
        allow_commands: merge_opt_unique_vec(&base.allow_commands, overlay.allow_commands),
        deny_commands: merge_opt_unique_vec(&base.deny_commands, overlay.deny_commands),
        default_project_trust: overlay.default_project_trust.or(base.default_project_trust),
        shell_path: overlay.shell_path.or_else(|| base.shell_path.clone()),
        inherit_host_extensions: overlay
            .inherit_host_extensions
            .or(base.inherit_host_extensions),
    }
}

fn mount_key(m: &MountConfig) -> &str {
    m.target.as_deref().unwrap_or(m.source.as_str())
}

fn merge_mounts(base: &mut Vec<MountConfig>, overlay: Vec<MountConfig>) {
    for mount in overlay {
        let key = mount_key(&mount).to_string();
        if let Some(existing) = base.iter_mut().find(|m| mount_key(m) == key) {
            *existing = mount;
        } else {
            base.push(mount);
        }
    }
}

fn apply_command_overlay(base: &mut CommandConfig, ov: CommandConfigOverlay) {
    if let Some(bin) = ov.bin {
        base.bin = bin;
    }
    if let Some(container_bin) = ov.container_bin {
        base.container_bin = Some(container_bin);
    }
    if let Some(backend) = ov.backend {
        base.backend = Some(backend);
    }
    if let Some(docker) = ov.docker {
        base.docker = Some(merge_docker_overrides(&base.docker, docker));
    }
    if let Some(bwrap) = ov.bwrap {
        base.bwrap = Some(merge_bwrap_overrides(&base.bwrap, bwrap));
    }
    if let Some(perms) = ov.permissions {
        base.permissions = Some(merge_pi_permissions_overrides(&base.permissions, perms));
    }
    if let Some(workdir_access) = ov.workdir_access {
        base.workdir_access = workdir_access;
    }
    if let Some(writable_home) = ov.writable_home {
        base.writable_home = Some(writable_home);
    }
    if let Some(mount_host_bin) = ov.mount_host_bin {
        base.mount_host_bin = Some(mount_host_bin);
    }
    if let Some(mounts) = ov.mounts {
        merge_mounts(&mut base.mounts, mounts);
    }
    if let Some(env) = ov.env {
        base.env.extend(env);
    }
    if let Some(passthrough_env) = ov.passthrough_env {
        for var in passthrough_env {
            if !base.passthrough_env.contains(&var) {
                base.passthrough_env.push(var);
            }
        }
    }
    if let Some(args) = ov.args {
        base.args.extend(args);
    }
}

/// Returns `<dir>/coding_tools.yaml` if it exists as a regular file.
pub fn resolve_project_override_path(dir: &Path) -> Option<PathBuf> {
    let candidate = dir.join(PROJECT_CONFIG_FILENAME);
    candidate.is_file().then_some(candidate)
}

/// Merges a per-directory `coding_tools.yaml` document onto `base`.
///
/// An empty or comment-only YAML document is treated as a no-op overlay.
pub fn merge_project_config_from_str(
    base: &Config,
    raw: &str,
    override_path: &Path,
) -> Result<Config> {
    let value: serde_yaml::Value = serde_yaml::from_str(raw).with_context(|| {
        format!(
            "failed to parse project config override at '{}'",
            override_path.display()
        )
    })?;
    let mut merged = base.clone();
    merged.project_override_path = Some(override_path.to_path_buf());
    if value.is_null() {
        return Ok(merged);
    }
    let overlay: ConfigOverlay = serde_yaml::from_value(value).with_context(|| {
        format!(
            "failed to parse project config override at '{}'",
            override_path.display()
        )
    })?;

    if let Some(backend) = overlay.backend {
        merged.backend = backend;
    }
    if let Some(docker) = overlay.docker {
        merged.docker = merge_docker_config_cumulative(&merged.docker, docker);
    }
    if let Some(bwrap) = overlay.bwrap {
        merged.bwrap = merged.bwrap.with_overrides(Some(&bwrap));
    }
    if let Some(pi) = overlay.pi {
        if let Some(perms) = pi.permissions {
            merged.pi.permissions = merge_pi_permissions_cumulative(&merged.pi.permissions, perms);
        }
    }
    for (cmd_name, cmd_val) in overlay.commands {
        if cmd_val.is_null() {
            continue;
        }
        if let Some(existing) = merged.commands.get_mut(&cmd_name) {
            let cmd_ov: CommandConfigOverlay = serde_yaml::from_value(cmd_val).with_context(|| {
                format!(
                    "failed to parse override for command '{}' in '{}'",
                    cmd_name,
                    override_path.display()
                )
            })?;
            apply_command_overlay(existing, cmd_ov);
        } else {
            let cmd_cfg: CommandConfig = serde_yaml::from_value(cmd_val).with_context(|| {
                format!(
                    "failed to parse command '{}' in '{}' (new commands must specify 'bin')",
                    cmd_name,
                    override_path.display()
                )
            })?;
            merged.commands.insert(cmd_name, cmd_cfg);
        }
    }
    Ok(merged)
}

/// Loads and merges a per-directory `coding_tools.yaml` file onto `base`.
pub fn merge_project_config(base: &Config, override_path: &Path) -> Result<Config> {
    let raw = fs::read_to_string(override_path).with_context(|| {
        format!(
            "failed to read project config override at '{}'",
            override_path.display()
        )
    })?;
    merge_project_config_from_str(base, &raw, override_path)
}

/// If `<dir>/coding_tools.yaml` exists, loads and merges it onto `base`; otherwise returns `base` unchanged.
pub fn apply_project_config_in_dir(base: Config, dir: &Path) -> Result<Config> {
    match resolve_project_override_path(dir) {
        Some(path) => merge_project_config(&base, &path),
        None => Ok(base),
    }
}

fn yaml_scalar(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.contains(':')
        || value.contains('#')
        || value.contains('\'')
        || value.contains('"')
        || value.contains('\n')
        || value.starts_with(' ')
        || value.ends_with(' ')
        || value.starts_with('[')
        || value.starts_with('{')
        || value.starts_with('*')
        || value.starts_with('&')
        || value.starts_with('!');
    if !needs_quote {
        return value.to_string();
    }
    let escaped = value.replace('\'', "''");
    format!("'{escaped}'")
}

/// Returns human-readable format guidance for `isolate.yaml` and `coding_tools.yaml`.
pub fn format_config_guidance() -> &'static str {
    r#"# isolate.yaml / coding_tools.yaml format guide
#
# Config locations:
#   Global:        ~/.config/ai/isolate.yaml  (override with -c / --config)
#   Per-directory: <dir>/coding_tools.yaml    (auto-loaded by `ai isolate <dir>` and `ai swarm <dir> <branch>`)
#
# Both files accept the exact same directives. When <dir>/coding_tools.yaml exists,
# it is merged cumulatively on top of isolate.yaml:
#   - Scalar fields override isolate.yaml.
#   - Lists (mounts, passthrough_env, args, extra_args, forward_host_ports, dns, tools,
#     deny_tools, allow_commands, deny_commands) are cumulative (deduplicated; a mount
#     with the same target replaces the base mount entry).
#   - Maps (commands.<name>.env) merge by key (project values override global values).
#   - Existing commands may be partially overridden without repeating `bin`.
#
# Top-level schema:
backend: docker                 # docker | bwrap

docker:
  image: isolate                # Docker image name
  # network: bridge             # Optional Docker network name
  block_local_network: true     # Block host/LAN access except forwarded ports
  shm_size: 512m                # /dev/shm size
  enable_kvm: true              # Pass /dev/kvm when available on host
  forward_host_ports:           # Host TCP ports forwarded onto container 127.0.0.1:<port>
    - 9931
  dns:
    - 1.1.1.1
    - 8.8.8.8
  cap_drop_all: true
  no_new_privileges: true
  read_only_rootfs: false
  extra_args: []                # Extra flags passed to `docker run`

bwrap:
  share_net: true
  extra_args: []                # Extra flags passed to `bwrap`

pi:
  permissions:
    allow_all_tools: true       # Enable read, bash, edit, write, grep, find, ls
    allow_all_commands: true    # Allow all bash commands unless denied
    # tools: [read, bash]       # Explicit defaultTools override
    # deny_tools: []            # Tool names/globs to block
    # allow_commands: []        # Allowed bash globs when allow_all_commands: false
    # deny_commands: []         # Denied bash globs (always take precedence)
    default_project_trust: always  # always | ask | never
    shell_path: /bin/bash
    inherit_host_extensions: false

commands:
  <name>:                       # e.g. pi, agy, bash
    bin: /path/to/host/bin      # Required only when defining a brand-new command
    # container_bin: /bin/bash  # Binary path inside the container
    # backend: docker           # Optional per-command backend override
    # docker: { ... }           # Optional per-command docker overrides
    # bwrap: { ... }            # Optional per-command bwrap overrides
    # permissions: { ... }      # Optional per-command pi permissions overrides
    workdir_access: read_write  # read_write | read_only | none
    writable_home: true         # Ephemeral tmpfs $HOME (default true for agy/pi)
    mount_host_bin: false       # Bind-mount host `bin` into Docker (default false for pi)
    mounts:
      - source: /host/path
        target: /container/path
        readonly: false
        optional: false
        create_if_missing: false
        copy: false             # true copies at startup instead of bind-mounting
    env:
      KEY: value
    passthrough_env:
      - MY_ENV_VAR
    args: []
#
# Helper commands:
#   ai config file
#   ai config show <shell|agy|pi>
#   ai config mount <HOST_DIR> <CONTAINER_DIR>
#   ai config port <PORT>
"#
}

/// Returns instructions and a YAML stanza for mounting `host_dir` at `container_dir`.
pub fn format_mount_instructions(host_dir: &str, container_dir: &str) -> String {
    let src = yaml_scalar(host_dir);
    let dst = yaml_scalar(container_dir);
    format!(
        r#"# To mount host directory '{host_dir}' at '{container_dir}' inside the container(s),
# add the stanza below to <dir>/coding_tools.yaml (per-project) or
# ~/.config/ai/isolate.yaml (global).
#
# In <dir>/coding_tools.yaml, `mounts` are appended to the command's existing
# mounts from isolate.yaml (a mount with the same `target` replaces it).
# Repeat the `mounts:` block under each command you use (e.g. pi, agy, bash).

commands:
  pi:
    mounts:
      - source: {src}
        target: {dst}
        readonly: false        # set to true for read-only access
        # optional: true       # skip mount if the host path does not exist
        # create_if_missing: true
        # copy: false          # true copies into the container at startup instead of bind-mounting
"#
    )
}

/// Returns a YAML stanza for forwarding a host TCP `port` into containers via the
/// host-side Unix-socket TCP tunnel (the same mechanism used for port `9931`).
pub fn format_port_forward_stanza(port: u16) -> Result<String> {
    if port == 0 {
        anyhow::bail!("port number must be between 1 and 65535");
    }
    let ports_list = if port == 9931 {
        "    - 9931\n".to_string()
    } else {
        format!("    - 9931\n    - {port}\n")
    };
    let default_note = if port == 9931 {
        "# Port 9931 is already forwarded by default for host llama-cpp.\n"
    } else {
        "# Includes 9931 to keep the default host llama-cpp forward active.\n# Remove `9931` to replace it, or set `forward_host_ports: []` to disable forwarding.\n"
    };
    Ok(format!(
        r#"# Forward container 127.0.0.1:{port} / localhost:{port} to host 127.0.0.1:{port}
# via the host-side Unix-socket TCP tunnel (works even when block_local_network: true).
# Add to <dir>/coding_tools.yaml (per-project) or ~/.config/ai/isolate.yaml (global):
{default_note}
docker:
  forward_host_ports:
{ports_list}
# To forward only for a specific command instead, nest under commands.<name>:
# commands:
#   pi:
#     docker:
#       forward_host_ports:
#         - {port}
"#
    ))
}
