use crate::isolate::config::{expand_tilde, PiPermissionsConfig, PI_ALL_LINUX_TOOLS};
use crate::isolate::credentials::SeedCopy;
use crate::isolate::runner::{ExtraMount, HostContext, InvocationOverrides};
use anyhow::{Context, Result};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default relative path under `$HOME` where Pi reads its user-level `settings.json`.
pub const PI_SETTINGS_REL_PATH: &str = ".pi/agent/settings.json";

/// Container directory where the read-only Pi permissions policy extension is mounted when
/// command- or tool-level restrictions are configured.
pub const PI_POLICY_EXTENSION_CONTAINER_DIR: &str = "/run/isolate-pi";

/// Container path to the read-only Pi permissions policy extension loaded via `settings.json`.
pub const PI_POLICY_EXTENSION_CONTAINER_PATH: &str = "/run/isolate-pi/ai-isolate-permissions.js";

static PI_SETTINGS_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolves the host/container path where Pi reads its user-level `settings.json`, honoring
/// `PI_CODING_AGENT_DIR` when set and non-empty.
pub fn pi_settings_path(ctx: &HostContext) -> PathBuf {
    if let Some(dir) = ctx
        .env_vars
        .get("PI_CODING_AGENT_DIR")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        expand_tilde(dir, &ctx.home).join("settings.json")
    } else {
        ctx.home.join(PI_SETTINGS_REL_PATH)
    }
}

/// Simple glob matcher supporting `*` (matches zero or more arbitrary characters, including
/// newlines) and `?` (matches any single character).
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Computes the effective `defaultTools` array for Pi's container `settings.json` from `perms`.
pub fn resolve_pi_default_tools(perms: &PiPermissionsConfig) -> Vec<String> {
    let base: Vec<String> = match &perms.tools {
        Some(explicit) => explicit.clone(),
        None if perms.allow_all_tools => {
            PI_ALL_LINUX_TOOLS.iter().map(|s| (*s).to_string()).collect()
        }
        None => Vec::new(),
    };

    let deny_patterns: Vec<&str> = perms
        .deny_tools
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(base.len());
    for raw in base {
        let tool = raw.trim();
        if tool.is_empty() {
            continue;
        }
        let check_name = tool.strip_prefix('+').unwrap_or(tool);
        if deny_patterns.iter().any(|pat| glob_matches(pat, check_name)) {
            continue;
        }
        if seen.insert(tool.to_string()) {
            out.push(tool.to_string());
        }
    }
    out
}

/// Builds the container `~/.pi/agent/settings.json` JSON content by merging `perms` on top of
/// any existing host `settings.json` (preserving unrelated user settings such as `defaultProvider`,
/// `defaultModel`, `defaultThinkingLevel`, `theme`, `packages`, and existing `extensions`).
pub fn build_pi_settings_json(
    existing_raw: Option<&str>,
    perms: &PiPermissionsConfig,
    policy_extension_path: Option<&str>,
) -> Result<String> {
    let mut root = match existing_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match serde_json::from_str::<JsonValue>(raw) {
            Ok(JsonValue::Object(map)) => map,
            _ => JsonMap::new(),
        },
        None => JsonMap::new(),
    };

    let default_tools = resolve_pi_default_tools(perms);
    root.insert(
        "defaultTools".to_string(),
        JsonValue::Array(default_tools.into_iter().map(JsonValue::String).collect()),
    );
    root.insert(
        "defaultProjectTrust".to_string(),
        JsonValue::String(perms.default_project_trust.as_str().to_string()),
    );

    if let Some(shell) = perms
        .shell_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        root.insert(
            "shellPath".to_string(),
            JsonValue::String(shell.to_string()),
        );
    }

    if perms.inherit_host_extensions {
        if let Some(ext_path) = policy_extension_path {
            let mut extensions = match root.remove("extensions") {
                Some(JsonValue::Array(arr)) => arr,
                _ => Vec::new(),
            };
            let already_present = extensions.iter().any(|v| v.as_str() == Some(ext_path));
            if !already_present {
                extensions.push(JsonValue::String(ext_path.to_string()));
            }
            root.insert("extensions".to_string(), JsonValue::Array(extensions));
        }
    } else {
        // Prevent host-installed Pi packages and `~/.pi/agent/extensions/*` (such as host
        // permission gates with interactive "ask" rules that fail with "ask rule requires UI"
        // under headless `ai swarm` / `ai agent` / `ai review`) from loading inside containers,
        // while keeping Pi's built-in extensions (`builtin:llama.cpp`, `builtin:mcp`,
        // `builtin:codemode`, `builtin:tool-search`) active.
        root.insert("packages".to_string(), JsonValue::Array(Vec::new()));
        let mut extensions = vec![
            JsonValue::String("!extensions/*".to_string()),
            JsonValue::String("!extensions/**/*".to_string()),
        ];
        if let Some(ext_path) = policy_extension_path {
            extensions.push(JsonValue::String(ext_path.to_string()));
        }
        root.insert("extensions".to_string(), JsonValue::Array(extensions));
    }

    let mut out = serde_json::to_string_pretty(&JsonValue::Object(root))
        .context("failed to serialize Pi container settings.json")?;
    out.push('\n');
    Ok(out)
}

/// Generates a self-contained ESM Pi extension (`ai-isolate-permissions.js`) that enforces
/// `deny_tools`, `deny_commands`, and `allow_all_commands` / `allow_commands` via Pi's
/// `tool_call` event hook.
pub fn build_pi_policy_extension_js(perms: &PiPermissionsConfig) -> Result<String> {
    let policy_json = serde_json::to_string(&serde_json::json!({
        "allowAllCommands": perms.allow_all_commands,
        "allowCommands": perms
            .allow_commands
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>(),
        "denyCommands": perms
            .deny_commands
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>(),
        "denyTools": perms
            .deny_tools
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>(),
    }))
    .context("failed to serialize Pi permissions policy")?;

    Ok(format!(
        r#"// Auto-generated by `ai` from isolate.yaml Pi permissions configuration.
const POLICY = {policy_json};

function globToRegex(pattern) {{
  const escaped = String(pattern).replace(/[.+^${{}}()|[\]\\]/g, '\\$&');
  const regexStr = '^' + escaped.replace(/\*/g, '.*').replace(/\?/g, '.') + '$';
  return new RegExp(regexStr, 's');
}}

function matchesAny(patterns, value) {{
  for (const pat of patterns) {{
    if (globToRegex(pat).test(value)) {{
      return pat;
    }}
  }}
  return null;
}}

export default function (pi) {{
  pi.on("tool_call", async (event) => {{
    const toolName = typeof event?.toolName === "string" ? event.toolName : "";
    const deniedTool = matchesAny(POLICY.denyTools, toolName);
    if (deniedTool !== null) {{
      return {{
        block: true,
        reason: `Tool '${{toolName}}' is denied by isolate.yaml pi permissions (matched '${{deniedTool}}')`,
      }};
    }}

    if (toolName === "bash") {{
      const command = typeof event?.input?.command === "string" ? event.input.command.trim() : "";
      const deniedCmd = matchesAny(POLICY.denyCommands, command);
      if (deniedCmd !== null) {{
        return {{
          block: true,
          reason: `Command blocked by isolate.yaml pi permissions deny_commands rule ('${{deniedCmd}}')`,
        }};
      }}
      if (!POLICY.allowAllCommands) {{
        const allowedCmd = matchesAny(POLICY.allowCommands, command);
        if (allowedCmd === null) {{
          return {{
            block: true,
            reason: "Command not permitted by isolate.yaml pi permissions (allow_all_commands is false)",
          }};
        }}
      }}
    }}

    return undefined;
  }});
}}
"#
    ))
}

fn allocate_pi_staging_dir_path(ctx: &HostContext) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() & 0xffff_ffff) as u32)
        .unwrap_or(0);
    let seq = PI_SETTINGS_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir_name = format!("ai-pi-{:x}-{:x}-{:x}", std::process::id(), nanos, seq);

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
        if !candidate.to_string_lossy().contains(':') {
            return candidate;
        }
    }

    PathBuf::from("/tmp").join(dir_name)
}

fn format_permissions_summary(perms: &PiPermissionsConfig) -> String {
    let tools = resolve_pi_default_tools(perms);
    let tools_desc = if tools.is_empty() {
        "none".to_string()
    } else {
        tools.join(",")
    };
    let cmds_desc = if perms.allow_all_commands {
        if perms.deny_commands.is_empty() {
            "allow all".to_string()
        } else {
            format!("allow all except {} deny rule(s)", perms.deny_commands.len())
        }
    } else {
        format!(
            "allowlist ({} allow, {} deny)",
            perms.allow_commands.len(),
            perms.deny_commands.len()
        )
    };
    format!(
        "tools=[{tools_desc}], commands={cmds_desc}, project_trust={}",
        perms.default_project_trust.as_str()
    )
}

/// Non-mutating `--dry-run` plan for Pi container `settings.json` and optional policy extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSettingsDryRunPlan {
    pub policy_ext_dir: Option<PathBuf>,
    pub summary: String,
}

impl PiSettingsDryRunPlan {
    /// Applies non-secret placeholder mounts to `overrides` for `--dry-run`.
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if let Some(ref ext_dir) = self.policy_ext_dir {
            overrides.extra_mounts.push(ExtraMount {
                source: ext_dir.clone(),
                target: PathBuf::from(PI_POLICY_EXTENSION_CONTAINER_DIR),
                readonly: true,
            });
        }
    }
}

/// Builds a non-mutating `--dry-run` plan for Pi permissions without writing files to disk.
pub fn plan_pi_settings_dry_run(
    perms: &PiPermissionsConfig,
    ctx: &HostContext,
) -> PiSettingsDryRunPlan {
    let policy_ext_dir = perms
        .requires_policy_extension()
        .then(|| allocate_pi_staging_dir_path(ctx).join("ext"));
    PiSettingsDryRunPlan {
        policy_ext_dir,
        summary: format_permissions_summary(perms),
    }
}

/// RAII guard owning the staged container `~/.pi/agent/settings.json` (merged with any existing
/// host `settings.json`) and optional read-only `ai-isolate-permissions.js` policy extension.
/// Automatically deletes all temporary host files when dropped.
pub struct StagedPiSettings {
    staging_dir: Option<PathBuf>,
    settings_file: PathBuf,
    target_settings_path: PathBuf,
    target_in_home: bool,
    policy_ext_dir: Option<PathBuf>,
    summary: String,
}

impl StagedPiSettings {
    /// Applies staged `settings.json` copy/mount and optional read-only policy extension mount to
    /// `overrides` so every `pi` container receives the configured permissions automatically.
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if self.target_in_home {
            overrides.extra_copies.push(SeedCopy {
                source: self.settings_file.clone(),
                target: self.target_settings_path.clone(),
                restrict_mode: true,
            });
        } else {
            overrides.extra_mounts.push(ExtraMount {
                source: self.settings_file.clone(),
                target: self.target_settings_path.clone(),
                readonly: true,
            });
        }
        if let Some(ref ext_dir) = self.policy_ext_dir {
            overrides.extra_mounts.push(ExtraMount {
                source: ext_dir.clone(),
                target: PathBuf::from(PI_POLICY_EXTENSION_CONTAINER_DIR),
                readonly: true,
            });
        }
    }

    /// Host path to the staged `0600` `settings.json`.
    pub fn staged_settings_path(&self) -> &Path {
        &self.settings_file
    }

    /// Host path to the staged policy extension directory, if policy enforcement is active.
    pub fn policy_ext_dir(&self) -> Option<&Path> {
        self.policy_ext_dir.as_deref()
    }

    /// Human-readable summary of effective Pi container permissions.
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

impl Drop for StagedPiSettings {
    fn drop(&mut self) {
        if let Some(dir) = self.staging_dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn write_private_file(path: &Path, content: &str, mode: u32) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("failed to create staged Pi file '{}'", path.display()))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("failed to write staged Pi file '{}'", path.display()))?;
    f.flush()?;
    Ok(())
}

/// Stages a merged container `settings.json` (and optional read-only `ai-isolate-permissions.js`
/// extension when command/tool restrictions are configured) into a private `0700` host directory.
/// Never modifies the host's real `~/.pi/agent/settings.json`.
pub fn prepare_pi_settings(
    perms: &PiPermissionsConfig,
    ctx: &HostContext,
) -> Result<StagedPiSettings> {
    let staging_dir = allocate_pi_staging_dir_path(ctx);
    fs::create_dir_all(&staging_dir).with_context(|| {
        format!(
            "failed to create private Pi settings staging directory '{}'",
            staging_dir.display()
        )
    })?;
    fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "failed to restrict permissions on Pi settings staging directory '{}'",
            staging_dir.display()
        )
    })?;

    let setup_result: Result<StagedPiSettings> = (|| {
        let policy_ext_dir = if perms.requires_policy_extension() {
            let ext_dir = staging_dir.join("ext");
            fs::create_dir_all(&ext_dir).with_context(|| {
                format!(
                    "failed to create Pi policy extension directory '{}'",
                    ext_dir.display()
                )
            })?;
            fs::set_permissions(&ext_dir, fs::Permissions::from_mode(0o700))?;
            let js = build_pi_policy_extension_js(perms)?;
            let ext_file = ext_dir.join("ai-isolate-permissions.js");
            write_private_file(&ext_file, &js, 0o600)?;
            Some(ext_dir)
        } else {
            None
        };

        let target_settings_path = pi_settings_path(ctx);
        let existing_raw = fs::read_to_string(&target_settings_path).ok();
        let policy_ext_container_path = policy_ext_dir
            .as_ref()
            .map(|_| PI_POLICY_EXTENSION_CONTAINER_PATH);
        let settings_json =
            build_pi_settings_json(existing_raw.as_deref(), perms, policy_ext_container_path)?;
        let settings_file = staging_dir.join("pi_settings.json");
        write_private_file(&settings_file, &settings_json, 0o600)?;

        let canonical_home = fs::canonicalize(&ctx.home).unwrap_or_else(|_| ctx.home.clone());
        let target_in_home = target_settings_path.starts_with(&ctx.home)
            || target_settings_path.starts_with(&canonical_home);

        Ok(StagedPiSettings {
            staging_dir: Some(staging_dir.clone()),
            settings_file,
            target_settings_path,
            target_in_home,
            policy_ext_dir,
            summary: format_permissions_summary(perms),
        })
    })();

    match setup_result {
        Ok(staged) => Ok(staged),
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_dir);
            Err(err)
        }
    }
}
