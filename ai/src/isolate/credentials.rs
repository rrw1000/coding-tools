use crate::isolate::runner::HostContext;
use anyhow::{Context, Result};
use secret_service::{EncryptionType, SecretService};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Host environment variables automatically forwarded to `agy` containers when set.
pub const AGY_CREDENTIAL_ENV_VARS: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AGY_ADC_AUTH",
    "AGY_UNIFIED_LOGIN",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

/// Relative paths under `$HOME` containing `agy` config and file-backed credentials.
///
/// Ordered with `.gemini/config` first to match existing staging order.
pub const AGY_HOME_SEED_PATHS: &[&str] = &[
    ".gemini/config",
    ".gemini/antigravity-cli",
    ".config/antigravity",
    ".config/gcloud/application_default_credentials.json",
];

/// Host environment variables automatically forwarded to `pi` containers when set.
pub const PI_CREDENTIAL_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "XAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "CEREBRAS_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_ENDPOINT",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_PROFILE",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "LLAMA_BASE_URL",
    "LLAMA_API_KEY",
    "PI_CODING_AGENT_DIR",
];

/// Relative paths under `$HOME` containing `pi` config, auth, and file-backed credentials.
pub const PI_HOME_SEED_PATHS: &[&str] = &[
    ".pi/agent",
    ".config/gcloud/application_default_credentials.json",
];

/// An explicit host-to-container startup-copy seed (staged read-only from `source`, then copied
/// to `target` inside the container's writable tmpfs `$HOME`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedCopy {
    pub source: PathBuf,
    pub target: PathBuf,
    /// When `true`, `chmod 0600` is applied to the copied file inside the container.
    pub restrict_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyringTokenSpec {
    service: &'static str,
    username: &'static str,
    target_filename: &'static str,
}

const PRIMARY_KEYRING_TOKENS: &[KeyringTokenSpec] = &[
    // `agy` stores OAuth tokens via `zalando/go-keyring` under service="gemini" with
    // username="antigravity" (standard) and username="antigravity-unified" (unified login).
    KeyringTokenSpec {
        service: "gemini",
        username: "antigravity",
        target_filename: "antigravity-oauth-token",
    },
    KeyringTokenSpec {
        service: "gemini",
        username: "antigravity-unified",
        target_filename: "antigravity-oauth-token-unified",
    },
];

const FALLBACK_KEYRING_TOKENS: &[KeyringTokenSpec] = &[
    KeyringTokenSpec {
        service: "gemini",
        username: "jetski-cli",
        target_filename: "antigravity-oauth-token",
    },
    KeyringTokenSpec {
        service: "gemini",
        username: "jetski-cli-unified",
        target_filename: "antigravity-oauth-token-unified",
    },
    KeyringTokenSpec {
        service: "antigravity",
        username: "antigravity-oauth-token",
        target_filename: "antigravity-oauth-token",
    },
    KeyringTokenSpec {
        service: "antigravity",
        username: "antigravity-oauth-token-unified",
        target_filename: "antigravity-oauth-token-unified",
    },
];

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Abstraction over host OS keyring lookup (mockable in tests).
pub trait KeyringLookup {
    /// Looks up a secret stored under `(service, username)`.
    /// Returns `None` if unavailable or not found.
    fn lookup(&self, service: &str, username: &str) -> Option<String>;
}

/// Live host keyring lookup using native Linux Secret Service (`keyring` crate / D-Bus)
/// with `secret-tool` CLI fallback.
pub struct HostKeyringLookup<'a> {
    uid: u32,
    env_vars: &'a std::collections::BTreeMap<String, String>,
    path_env: Option<&'a OsStr>,
}

impl<'a> HostKeyringLookup<'a> {
    pub fn from_host_context(ctx: &'a HostContext) -> Self {
        Self {
            uid: ctx.uid,
            env_vars: &ctx.env_vars,
            path_env: ctx.path_env.as_deref(),
        }
    }

    fn has_dbus_session(&self) -> bool {
        if self
            .env_vars
            .get("DBUS_SESSION_BUS_ADDRESS")
            .is_some_and(|v| !v.trim().is_empty())
        {
            return true;
        }
        if let Some(runtime_dir) = self.env_vars.get("XDG_RUNTIME_DIR") {
            if Path::new(runtime_dir).join("bus").exists() {
                return true;
            }
        }
        PathBuf::from(format!("/run/user/{}/bus", self.uid)).exists()
    }
}

impl KeyringLookup for HostKeyringLookup<'_> {
    fn lookup(&self, service: &str, username: &str) -> Option<String> {
        if self.has_dbus_session() {
            if let Some(secret) = lookup_via_secret_service(service, username) {
                return Some(secret);
            }
        }
        lookup_via_secret_tool(service, username, self.path_env)
    }
}

fn lookup_via_secret_service(service: &str, username: &str) -> Option<String> {
    futures_lite::future::block_on(async {
        let ss = match SecretService::connect(EncryptionType::Dh).await {
            Ok(ss) => ss,
            Err(_) => SecretService::connect(EncryptionType::Plain).await.ok()?,
        };
        let attrs = HashMap::from([("service", service), ("username", username)]);
        let search = ss.search_items(attrs).await.ok()?;

        for item in search.unlocked.into_iter().chain(search.locked) {
            if item.is_locked().await.unwrap_or(false) && item.unlock().await.is_err() {
                continue;
            }
            if let Ok(bytes) = item.get_secret().await {
                if let Ok(secret) = String::from_utf8(bytes) {
                    if !secret.trim().is_empty() {
                        return Some(secret);
                    }
                }
            }
        }
        None
    })
}

fn lookup_via_secret_tool(
    service: &str,
    username: &str,
    path_env: Option<&OsStr>,
) -> Option<String> {
    let mut cmd = Command::new("secret-tool");
    cmd.args(["lookup", "service", service, "username", username])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = path_env {
        cmd.env("PATH", path);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let secret = String::from_utf8(output.stdout).ok()?;
    let trimmed = secret.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// RAII guard owning any temporary `0700` host directory holding extracted keyring credentials
/// staged for container startup. Automatically deletes the directory when dropped.
#[derive(Debug, Default)]
pub struct StagedCredentials {
    temp_dir: Option<PathBuf>,
    seeds: Vec<SeedCopy>,
}

impl StagedCredentials {
    /// Returns the staged `SeedCopy` entries to include in `InvocationOverrides::extra_copies`.
    pub fn seed_copies(&self) -> Vec<SeedCopy> {
        self.seeds.clone()
    }

    /// Returns `true` if temporary host files were created and require cleanup on drop.
    pub fn has_temp_files(&self) -> bool {
        self.temp_dir.is_some()
    }
}

impl Drop for StagedCredentials {
    fn drop(&mut self) {
        if let Some(dir) = self.temp_dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn non_empty_file_exists(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

fn create_private_staging_dir(ctx: &HostContext) -> Result<PathBuf> {
    let base = ctx
        .env_vars
        .get("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!(
        "ai-agy-creds-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).with_context(|| {
        format!(
            "failed to create private credential staging directory '{}'",
            dir.display()
        )
    })?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "failed to restrict permissions on credential staging directory '{}'",
            dir.display()
        )
    })?;
    Ok(dir)
}

fn write_secret_file(dir: &Path, filename: &str, content: &str) -> Result<PathBuf> {
    let path = dir.join(filename);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| {
            format!(
                "failed to create staged credential file '{}'",
                path.display()
            )
        })?;
    file.write_all(content.as_bytes()).with_context(|| {
        format!(
            "failed to write staged credential file '{}'",
            path.display()
        )
    })?;
    file.flush()?;
    Ok(path)
}

/// Extracts any host keyring-backed `agy` OAuth credentials that are not already present as
/// files under `~/.gemini/antigravity-cli/` and stages them in a private `0700` host directory
/// so the isolated container can copy them into its ephemeral tmpfs `$HOME`.
pub fn stage_agy_host_credentials(ctx: &HostContext) -> Result<StagedCredentials> {
    let lookup = HostKeyringLookup::from_host_context(ctx);
    stage_agy_host_credentials_with_lookup(ctx, &lookup)
}

/// Testable core of [`stage_agy_host_credentials`] accepting a custom [`KeyringLookup`].
pub fn stage_agy_host_credentials_with_lookup(
    ctx: &HostContext,
    lookup: &dyn KeyringLookup,
) -> Result<StagedCredentials> {
    let cli_dir = ctx.home.join(".gemini").join("antigravity-cli");
    let std_token_path = cli_dir.join("antigravity-oauth-token");
    let unified_token_path = cli_dir.join("antigravity-oauth-token-unified");

    let has_std_file = non_empty_file_exists(&std_token_path);
    let has_unified_file = non_empty_file_exists(&unified_token_path);

    let mut extracted: Vec<(&'static str, String)> = Vec::new();
    let mut has_std = has_std_file;
    let mut has_unified = has_unified_file;

    for spec in PRIMARY_KEYRING_TOKENS {
        let already_have = match spec.target_filename {
            "antigravity-oauth-token" => has_std,
            "antigravity-oauth-token-unified" => has_unified,
            _ => false,
        };
        if already_have {
            continue;
        }
        if let Some(secret) = lookup.lookup(spec.service, spec.username) {
            if spec.target_filename == "antigravity-oauth-token" {
                has_std = true;
            } else if spec.target_filename == "antigravity-oauth-token-unified" {
                has_unified = true;
            }
            extracted.push((spec.target_filename, secret));
        }
    }

    if !has_std && !has_unified {
        for spec in FALLBACK_KEYRING_TOKENS {
            if let Some(secret) = lookup.lookup(spec.service, spec.username) {
                if spec.target_filename == "antigravity-oauth-token" {
                    has_std = true;
                } else if spec.target_filename == "antigravity-oauth-token-unified" {
                    has_unified = true;
                }
                extracted.push((spec.target_filename, secret));
                break;
            }
        }
    }

    // Mirror between standard and unified token slots when only one slot was found in the keyring
    // so `agy` inside the container finds the token regardless of whether unified login is active.
    let has_unified_marker = cli_dir.join("antigravity-unified-session").exists();
    if !has_std && has_unified {
        if let Some((_, secret)) = extracted
            .iter()
            .find(|(name, _)| *name == "antigravity-oauth-token-unified")
            .cloned()
        {
            extracted.push(("antigravity-oauth-token", secret));
        }
    } else if has_std && !has_unified && has_unified_marker {
        if let Some((_, secret)) = extracted
            .iter()
            .find(|(name, _)| *name == "antigravity-oauth-token")
            .cloned()
        {
            extracted.push(("antigravity-oauth-token-unified", secret));
        }
    }

    if extracted.is_empty() {
        return Ok(StagedCredentials::default());
    }

    let temp_dir = create_private_staging_dir(ctx)?;
    let mut staged = StagedCredentials {
        temp_dir: Some(temp_dir.clone()),
        seeds: Vec::with_capacity(extracted.len()),
    };

    for (filename, secret) in extracted {
        let host_path = write_secret_file(&temp_dir, filename, &secret)?;
        staged.seeds.push(SeedCopy {
            source: host_path,
            target: cli_dir.join(filename),
            restrict_mode: true,
        });
    }

    Ok(staged)
}
