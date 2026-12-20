use crate::swarm::git::validate_branch_name;
use crate::swarm::{validate_agent_command, validate_agent_name};
use crate::isolate::config::expand_tilde;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Default agent command used when omitted in `project.yaml` or on the CLI.
pub const DEFAULT_AGENT_COMMAND: &str = "agy";

fn default_instance_count() -> usize {
    1
}

/// Default filename created by `ai project new` when no path is specified.
pub const DEFAULT_PROJECT_FILENAME: &str = "project.yaml";

/// Default placeholder prompt written into newly created project YAML files.
pub const DEFAULT_PROJECT_PROMPT: &str = "Describe the task for the agent here.";

/// A single role entry inside `project.yaml`'s `agents:` composition stanza.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCompositionEntry {
    /// Base name for this agent role (e.g. `coder`, `reviewer`).
    pub name: String,
    /// Number of instances to launch for this role (default: 1).
    /// When `count == 1`, the instance is named `<name>`; when `count > 1`, instances are
    /// named `<name>-1`, `<name>-2`, ..., `<name>-<count>`.
    #[serde(default = "default_instance_count")]
    pub count: usize,
    /// Agent command to execute (default: `"agy"`).
    #[serde(default)]
    pub command: Option<String>,
    /// Role-specific prompt for instances of this agent.
    pub prompt: String,
    /// Mount `<cwd>` read-only for this agent role (default: `false`).
    #[serde(default)]
    pub readonly: bool,
    /// Optional per-role override of `--max-iterations`.
    #[serde(default)]
    pub max_iterations: Option<usize>,
}

/// Concrete expanded agent instance ready to run as part of a project composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgentInstance {
    pub name: String,
    pub role: String,
    pub command: String,
    pub prompt: String,
    pub readonly: bool,
    pub max_iterations: usize,
}

/// Raw YAML schema for an `ai` project file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// Agent name used for single-agent runs (and `ai review`).
    /// Defaults to a sanitized form of the project filename stem when omitted.
    #[serde(default)]
    pub name: Option<String>,
    /// Target working directory exposed inside the container.
    pub cwd: String,
    /// Shared host directory where the communication server logs all messages.
    pub commdir: String,
    /// Optional target git branch name into which completed swarm work is merged
    /// (created if it does not exist).
    #[serde(default)]
    pub branch: Option<String>,
    /// Shared project goal / task prompt (for `ai swarm`) or review focus (for `ai review`).
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional multi-agent composition stanza specifying which mix of agents to run and how
    /// many instances of each to launch.
    #[serde(default)]
    pub agents: Vec<AgentCompositionEntry>,
}

/// Loaded and resolved project configuration ready for `ai swarm` or `ai review`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    pub path: PathBuf,
    pub name: String,
    pub cwd: PathBuf,
    pub commdir: PathBuf,
    pub branch: Option<String>,
    pub prompt: Option<String>,
    pub agents: Vec<AgentCompositionEntry>,
}

impl ResolvedProject {
    /// Expands this project's `agents:` composition (or falls back to single-agent mode if
    /// `agents:` is empty) into concrete agent instances to run.
    pub fn expand_agent_instances(
        &self,
        cli_command: Option<&str>,
        cli_prompt: Option<&str>,
        cli_name: Option<&str>,
        default_max_iterations: usize,
    ) -> Result<Vec<ResolvedAgentInstance>> {
        if default_max_iterations == 0 {
            bail!("--max-iterations must be at least 1");
        }
        if let Some(cmd) = cli_command {
            validate_agent_command(cmd)?;
        }

        let shared_prompt = cli_prompt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.prompt.as_deref());

        if self.agents.is_empty() {
            let command = cli_command.unwrap_or(DEFAULT_AGENT_COMMAND);
            validate_agent_command(command)?;
            let name = match cli_name {
                Some(n) => {
                    validate_agent_name(n)?;
                    n.to_string()
                }
                None => self.name.clone(),
            };
            let Some(prompt) = shared_prompt else {
                bail!(
                    "PROMPT is required: set 'prompt' (or an 'agents' stanza) in '{}' or pass PROMPT on the command line",
                    self.path.display()
                );
            };
            return Ok(vec![ResolvedAgentInstance {
                name: name.clone(),
                role: name,
                command: command.to_string(),
                prompt: prompt.to_string(),
                readonly: false,
                max_iterations: default_max_iterations,
            }]);
        }

        if let Some(n) = cli_name {
            validate_agent_name(n)?;
            if self.agents.len() > 1 || self.agents.first().is_some_and(|e| e.count != 1) {
                bail!(
                    "--name cannot be used with a multi-agent 'agents' stanza in '{}'",
                    self.path.display()
                );
            }
        }

        let mut instances = Vec::new();
        let mut seen_names = BTreeSet::new();

        for entry in &self.agents {
            validate_agent_name(&entry.name).with_context(|| {
                format!(
                    "invalid agent role name '{}' in '{}'",
                    entry.name,
                    self.path.display()
                )
            })?;
            if entry.count == 0 {
                bail!(
                    "agent '{}' in '{}' must have count >= 1",
                    entry.name,
                    self.path.display()
                );
            }
            let role_prompt = entry.prompt.replace("\r\n", "\n").trim().to_string();
            if role_prompt.is_empty() {
                bail!(
                    "agent '{}' in '{}' must have a non-empty prompt",
                    entry.name,
                    self.path.display()
                );
            }
            let command = cli_command
                .or(entry.command.as_deref())
                .unwrap_or(DEFAULT_AGENT_COMMAND);
            validate_agent_command(command).with_context(|| {
                format!(
                    "invalid command '{}' for agent '{}' in '{}'",
                    command,
                    entry.name,
                    self.path.display()
                )
            })?;
            let max_iterations = entry.max_iterations.unwrap_or(default_max_iterations);
            if max_iterations == 0 {
                bail!(
                    "agent '{}' in '{}' must have max_iterations >= 1",
                    entry.name,
                    self.path.display()
                );
            }

            let combined_prompt = match shared_prompt {
                Some(shared) if shared != role_prompt => format!(
                    "Project goal:\n{shared}\n\nRole instructions ({}):\n{role_prompt}",
                    entry.name
                ),
                _ => role_prompt,
            };

            for idx in 1..=entry.count {
                let instance_name = if let Some(override_name) = cli_name {
                    override_name.to_string()
                } else if entry.count == 1 {
                    entry.name.clone()
                } else {
                    format!("{}-{}", entry.name, idx)
                };
                validate_agent_name(&instance_name)?;
                if !seen_names.insert(instance_name.clone()) {
                    bail!(
                        "duplicate agent instance name '{}' in '{}' (check agents stanza)",
                        instance_name,
                        self.path.display()
                    );
                }
                instances.push(ResolvedAgentInstance {
                    name: instance_name,
                    role: entry.name.clone(),
                    command: command.to_string(),
                    prompt: combined_prompt.clone(),
                    readonly: entry.readonly,
                    max_iterations,
                });
            }
        }

        Ok(instances)
    }
}

/// Options for `ai project new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProjectOptions {
    pub path: PathBuf,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub commdir: Option<String>,
    pub branch: Option<String>,
    pub prompt: Option<String>,
    pub force: bool,
}

impl Default for NewProjectOptions {
    fn default() -> Self {
        Self {
            path: PathBuf::from(DEFAULT_PROJECT_FILENAME),
            name: None,
            cwd: None,
            commdir: None,
            branch: None,
            prompt: None,
            force: false,
        }
    }
}

/// Derives a valid agent name from `path`'s file stem (or parent directory name if the file is
/// named `project.yaml`), falling back to `"agent"`.
pub fn derive_agent_name(path: &Path) -> String {
    let raw_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();

    let candidate = if raw_stem.eq_ignore_ascii_case("project") {
        path.parent()
            .and_then(|p| {
                if p.as_os_str().is_empty() {
                    std::env::current_dir().ok()
                } else {
                    Some(p.to_path_buf())
                }
            })
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| raw_stem.to_string())
    } else {
        raw_stem.to_string()
    };

    sanitize_agent_name(&candidate)
}

fn sanitize_agent_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if (ch.is_whitespace() || ch == '/' || ch == '\\')
            && !out.ends_with('-')
            && !out.is_empty()
        {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['-', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "agent".to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_project_path(raw: &str, base_dir: &Path, home: &Path) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("project path field cannot be empty");
    }
    let expanded = expand_tilde(trimmed, home);
    if expanded.is_absolute() || base_dir.as_os_str().is_empty() {
        Ok(expanded)
    } else {
        Ok(base_dir.join(expanded))
    }
}

/// Loads, parses, and resolves an `ai` project YAML file from `path`.
///
/// Relative `cwd` and `commdir` paths are resolved relative to the directory containing `path`,
/// and leading `~` is expanded using `home`.
pub fn load_project(path: &Path, home: &Path) -> Result<ResolvedProject> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read project file '{}'", path.display()))?;
    let cfg: ProjectConfig = serde_yaml::from_str(&raw)
        .with_context(|| format!("failed to parse project YAML at '{}'", path.display()))?;

    let base_dir = path.parent().unwrap_or_else(|| Path::new(""));
    let cwd = resolve_project_path(&cfg.cwd, base_dir, home)
        .with_context(|| format!("invalid 'cwd' in project file '{}'", path.display()))?;
    let commdir = resolve_project_path(&cfg.commdir, base_dir, home)
        .with_context(|| format!("invalid 'commdir' in project file '{}'", path.display()))?;

    let name = match cfg.name {
        Some(n) => {
            validate_agent_name(&n)
                .with_context(|| format!("invalid 'name' in project file '{}'", path.display()))?;
            n
        }
        None => derive_agent_name(path),
    };

    let branch = match cfg.branch {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                validate_branch_name(trimmed).with_context(|| {
                    format!("invalid 'branch' in project file '{}'", path.display())
                })?;
                Some(trimmed.to_string())
            }
        }
        None => None,
    };

    let prompt = cfg
        .prompt
        .map(|p| p.replace("\r\n", "\n").trim().to_string())
        .filter(|p| !p.is_empty());

    Ok(ResolvedProject {
        path: path.to_path_buf(),
        name,
        cwd,
        commdir,
        branch,
        prompt,
        agents: cfg.agents,
    })
}

fn yaml_scalar(value: &str) -> String {
    let serialized = serde_yaml::to_string(value).unwrap_or_else(|_| format!("{value:?}"));
    serialized.trim_end_matches('\n').to_string()
}

/// Renders a commented default project YAML document that round-trips cleanly through [`load_project`].
pub fn render_default_project_yaml(
    name: &str,
    cwd: &str,
    commdir: &str,
    branch: Option<&str>,
    prompt: &str,
) -> String {
    let name_yaml = yaml_scalar(name);
    let cwd_yaml = yaml_scalar(cwd);
    let commdir_yaml = yaml_scalar(commdir);
    let branch_line = match branch {
        Some(b) => format!("branch: {}\n", yaml_scalar(b)),
        None => "# branch: swarm/output  # Optional: git branch to merge completed swarm work into (created if missing)\n".to_string(),
    };

    let normalized_prompt = prompt.replace("\r\n", "\n");
    let mut prompt_block = String::new();
    for line in normalized_prompt.lines() {
        prompt_block.push_str("  ");
        prompt_block.push_str(line);
        prompt_block.push('\n');
    }
    if prompt_block.is_empty() {
        prompt_block.push_str("  \n");
    }

    format!(
        concat!(
            "# AI project configuration\n",
            "# Run with: ai swarm <this-file>   or   ai review <this-file>\n",
            "\n",
            "name: {name_yaml}\n",
            "cwd: {cwd_yaml}\n",
            "commdir: {commdir_yaml}\n",
            "{branch_line}",
            "prompt: |\n",
            "{prompt_block}",
            "\n",
            "# Agent composition: define the mix of agents and instance counts to run.\n",
            "# Remove or leave empty to run a single agent using the top-level name and prompt.\n",
            "agents:\n",
            "  - name: coder\n",
            "    count: 1\n",
            "    command: agy\n",
            "    prompt: |\n",
            "      Implement the requested changes cleanly with tests, and coordinate with teammates via the comms server.\n",
            "  - name: reviewer\n",
            "    count: 1\n",
            "    command: agy\n",
            "    readonly: true\n",
            "    prompt: |\n",
            "      Review teammate changes for style, logic, and security issues and share feedback via the comms server.\n",
        ),
        name_yaml = name_yaml,
        cwd_yaml = cwd_yaml,
        commdir_yaml = commdir_yaml,
        branch_line = branch_line,
        prompt_block = prompt_block,
    )
}

/// Creates a new default project YAML file at `opts.path`.
///
/// Refuses to overwrite an existing file unless `opts.force` is `true`.
pub fn create_project_file(opts: &NewProjectOptions) -> Result<PathBuf> {
    let name = match &opts.name {
        Some(n) => {
            validate_agent_name(n)?;
            n.clone()
        }
        None => derive_agent_name(&opts.path),
    };
    let cwd = opts.cwd.as_deref().unwrap_or(".");
    if cwd.trim().is_empty() {
        bail!("--cwd cannot be empty");
    }
    let commdir = opts.commdir.as_deref().unwrap_or("./comms");
    if commdir.trim().is_empty() {
        bail!("--commdir cannot be empty");
    }
    let branch = match opts.branch.as_deref() {
        Some(b) => {
            let trimmed = b.trim();
            validate_branch_name(trimmed).context("invalid --branch value")?;
            Some(trimmed)
        }
        None => None,
    };
    let prompt = opts.prompt.as_deref().unwrap_or(DEFAULT_PROJECT_PROMPT);

    if let Some(parent) = opts.path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create directory '{}' for project file",
                    parent.display()
                )
            })?;
        }
    }

    let content = render_default_project_yaml(&name, cwd, commdir, branch, prompt);

    if opts.force {
        fs::write(&opts.path, content.as_bytes()).with_context(|| {
            format!("failed to write project file '{}'", opts.path.display())
        })?;
    } else {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&opts.path)
        {
            Ok(mut file) => {
                file.write_all(content.as_bytes()).with_context(|| {
                    format!("failed to write project file '{}'", opts.path.display())
                })?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!(
                    "project file '{}' already exists (pass --force to overwrite)",
                    opts.path.display()
                );
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to create project file '{}'", opts.path.display())
                });
            }
        }
    }

    Ok(opts.path.clone())
}
