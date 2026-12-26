use crate::isolate::config::expand_tilde;
use crate::mcp::{validate_mcp_servers, McpServerConfig};
use crate::swarm::git::validate_branch_name;
use crate::swarm::{validate_agent_command, validate_agent_name};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Default agent command used when omitted in `swarm.yaml` or on the CLI.
pub const DEFAULT_AGENT_COMMAND: &str = "agy";

/// Default coordinator agent name when omitted in `swarm.yaml`.
pub const DEFAULT_COORDINATOR_NAME: &str = "coordinator";

/// Default maximum coordinator turns when omitted in `swarm.yaml` and on the CLI.
pub const DEFAULT_COORDINATOR_MAX_ITERATIONS: usize = 20;

fn default_instance_count() -> usize {
    1
}

/// Fixed filename for swarm project configuration files (`swarm.yaml`).
pub const DEFAULT_PROJECT_FILENAME: &str = "swarm.yaml";

/// Legacy / alternate project configuration filename (`project.yaml`).
pub const LEGACY_PROJECT_FILENAME: &str = "project.yaml";

/// Kind of recorded user interaction during an `ai isolate` session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    /// A prompt submitted by the user to the agent.
    Prompt,
    /// A question/prompt posed by the agent and the user's response to it.
    QuestionResponse,
}

/// A single chronological prompt or question-response pair recorded during an `ai isolate` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedInteraction {
    pub kind: InteractionKind,
    /// Optional RFC 3339 UTC timestamp for this interaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Prompt text submitted by the user (present for `kind: prompt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Question or prompt posed to the user (present for `kind: question_response`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// User's response to `question` (present for `kind: question_response`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
}

/// Summary and replayable transcript of prompts and user responses from a single `ai isolate` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolateSessionRecord {
    /// RFC 3339 UTC timestamp when the recorded session finished.
    pub timestamp: String,
    /// Isolated command executed (e.g. `agy`, `pi`).
    pub command: String,
    /// Extra CLI arguments passed to `command` (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional agent conversation or session identifier captured from the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// Concise summary of the prompts used and the user's responses/decisions.
    pub summary: String,
    /// Chronological list of user prompts and responses to agent prompts for replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interactions: Vec<RecordedInteraction>,
}

/// Default target git branch written into newly created project YAML files.
pub const DEFAULT_PROJECT_BRANCH: &str = "main";

/// Default placeholder prompt written into newly created project YAML files.
pub const DEFAULT_PROJECT_PROMPT: &str = "Describe the task for the agent here.";

/// Default coordinator prompt written into newly created project YAML files.
pub const DEFAULT_COORDINATOR_PROMPT: &str = "Break down the project goal, launch coder and reviewer workers within limits, track progress via comms and git, and finish once changes are verified.";

/// A single role entry inside `swarm.yaml`'s `agents:` composition stanza.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCompositionEntry {
    /// Base name for this agent role (e.g. `coder`, `reviewer`).
    pub name: String,
    /// Maximum concurrent instances allowed for this role (default: 1; also accepts `max_concurrent`).
    /// In static expansion (`expand_agent_instances`), `count == 1` names the instance `<name>`
    /// and `count > 1` names instances `<name>-1`, ..., `<name>-<count>`.
    #[serde(default = "default_instance_count", alias = "max_concurrent")]
    pub count: usize,
    /// Optional maximum total instances of this role that may be started across an entire swarm run.
    #[serde(default)]
    pub max_total: Option<usize>,
    /// Agent command to execute (default: `"agy"`; supported: `"agy"`, `"pi"`).
    #[serde(default)]
    pub command: Option<String>,
    /// Optional model identifier passed via `--model` (overrides top-level `model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Role-specific prompt for instances of this agent.
    pub prompt: String,
    /// Mount `<cwd>` read-only for this agent role (default: `false`).
    #[serde(default)]
    pub readonly: bool,
    /// Optional per-role override of `--max-iterations`.
    #[serde(default)]
    pub max_iterations: Option<usize>,
}

/// Global swarm limits configured in `swarm.yaml`'s `limits:` stanza.
///
/// These limits are communicated to the coordinator agent and programmatically enforced by
/// the host orchestrator independent of the coordinator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmLimitsConfig {
    /// Maximum number of worker agents allowed to run concurrently across all roles.
    /// Defaults to the sum of per-role `count` limits when omitted.
    #[serde(default)]
    pub max_concurrent_agents: Option<usize>,
    /// Optional maximum total number of worker agent starts across the entire swarm run.
    #[serde(default)]
    pub max_total_agents: Option<usize>,
}

/// Optional coordinator agent settings configured in `swarm.yaml`'s `coordinator:` stanza.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorConfig {
    /// Agent name for the coordinator (default: `"coordinator"`).
    #[serde(default)]
    pub name: Option<String>,
    /// Agent command to execute for the coordinator (default: `"agy"`; supported: `"agy"`, `"pi"`).
    #[serde(default)]
    pub command: Option<String>,
    /// Optional model identifier passed via `--model` (overrides top-level `model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional extra instructions appended to the coordinator's prompt.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional maximum number of coordinator iterations/turns (default: 20).
    #[serde(default)]
    pub max_iterations: Option<usize>,
}

/// Resolved worker role template and per-role limits for a coordinator-managed swarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSwarmRole {
    pub name: String,
    pub command: String,
    pub model: Option<String>,
    pub prompt: String,
    pub readonly: bool,
    /// Maximum simultaneously active instances of this role.
    pub max_concurrent: usize,
    /// Optional maximum total starts of this role across the swarm run.
    pub max_total: Option<usize>,
    /// Maximum autonomous iterations allowed for each instance of this role.
    pub max_iterations: usize,
}

/// Resolved global worker limits enforced programmatically by the swarm orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSwarmLimits {
    pub max_concurrent_agents: usize,
    pub max_total_agents: Option<usize>,
}

/// Resolved coordinator agent configuration for a swarm run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCoordinator {
    pub name: String,
    pub command: String,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub max_iterations: usize,
}

/// Complete resolved specification for a coordinator-managed `ai swarm` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSwarmSpec {
    pub project_goal: Option<String>,
    pub coordinator: ResolvedCoordinator,
    pub limits: ResolvedSwarmLimits,
    pub roles: Vec<ResolvedSwarmRole>,
}

/// Concrete expanded agent instance ready to run as part of a project composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgentInstance {
    pub name: String,
    pub role: String,
    pub command: String,
    pub model: Option<String>,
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
    /// Optional default model identifier passed via `--model` to coordinator, worker, and review
    /// agents unless overridden on `coordinator.model` or `agents[].model`.
    #[serde(default)]
    pub model: Option<String>,
    /// Shared project goal / task prompt (for `ai swarm`) or review focus (for `ai review`).
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional multi-agent composition stanza specifying which mix of agents to run and how
    /// many instances of each to launch.
    #[serde(default)]
    pub agents: Vec<AgentCompositionEntry>,
    /// Optional global swarm concurrency and total-spawn limits.
    #[serde(default)]
    pub limits: SwarmLimitsConfig,
    /// Optional coordinator agent overrides.
    #[serde(default)]
    pub coordinator: CoordinatorConfig,
    /// Optional MCP servers forwarded and mechanically authenticated for all agents
    /// (including the coordinator) using API keys read from host environment variables.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Recorded `ai isolate` sessions (summaries, prompts, and user responses) stored for replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<IsolateSessionRecord>,
}

/// Loaded and resolved project configuration ready for `ai swarm` or `ai review`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    pub path: PathBuf,
    pub name: String,
    pub cwd: PathBuf,
    pub commdir: PathBuf,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub agents: Vec<AgentCompositionEntry>,
    pub limits: SwarmLimitsConfig,
    pub coordinator: CoordinatorConfig,
    pub mcp_servers: Vec<McpServerConfig>,
    pub sessions: Vec<IsolateSessionRecord>,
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
                model: self.model.clone(),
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
            let model = normalize_optional_model(entry.model.as_deref())
                .with_context(|| {
                    format!(
                        "invalid model for agent '{}' in '{}'",
                        entry.name,
                        self.path.display()
                    )
                })?
                .or_else(|| self.model.clone());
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
                    model: model.clone(),
                    prompt: combined_prompt.clone(),
                    readonly: entry.readonly,
                    max_iterations,
                });
            }
        }

        Ok(instances)
    }

    /// Resolves this project into a validated coordinator-managed swarm specification, including
    /// coordinator settings, available worker roles, and programmatically enforced limits.
    pub fn resolve_swarm_spec(
        &self,
        cli_command: Option<&str>,
        cli_prompt: Option<&str>,
        cli_name: Option<&str>,
        default_max_iterations: usize,
        cli_coordinator_max_iterations: Option<usize>,
    ) -> Result<ResolvedSwarmSpec> {
        if default_max_iterations == 0 {
            bail!("--max-iterations must be at least 1");
        }
        if let Some(cmd) = cli_command {
            validate_agent_command(cmd)?;
        }
        if let Some(0) = cli_coordinator_max_iterations {
            bail!("--coordinator-max-iterations must be at least 1");
        }
        if let Some(0) = self.limits.max_concurrent_agents {
            bail!(
                "limits.max_concurrent_agents in '{}' must be at least 1",
                self.path.display()
            );
        }
        if let Some(0) = self.limits.max_total_agents {
            bail!(
                "limits.max_total_agents in '{}' must be at least 1",
                self.path.display()
            );
        }

        let coordinator_name = match self.coordinator.name.as_deref() {
            Some(n) => {
                validate_agent_name(n).with_context(|| {
                    format!(
                        "invalid coordinator.name '{}' in '{}'",
                        n,
                        self.path.display()
                    )
                })?;
                n.to_string()
            }
            None => DEFAULT_COORDINATOR_NAME.to_string(),
        };
        let coordinator_command = cli_command
            .or(self.coordinator.command.as_deref())
            .unwrap_or(DEFAULT_AGENT_COMMAND);
        validate_agent_command(coordinator_command).with_context(|| {
            format!(
                "invalid coordinator command '{}' in '{}'",
                coordinator_command,
                self.path.display()
            )
        })?;
        let coordinator_model = normalize_optional_model(self.coordinator.model.as_deref())
            .with_context(|| format!("invalid coordinator.model in '{}'", self.path.display()))?
            .or_else(|| self.model.clone());
        let coordinator_max_iterations = cli_coordinator_max_iterations
            .or(self.coordinator.max_iterations)
            .unwrap_or(DEFAULT_COORDINATOR_MAX_ITERATIONS);
        if coordinator_max_iterations == 0 {
            bail!(
                "coordinator.max_iterations in '{}' must be at least 1",
                self.path.display()
            );
        }
        let coordinator_prompt = self
            .coordinator
            .prompt
            .as_deref()
            .map(|p| p.replace("\r\n", "\n").trim().to_string())
            .filter(|p| !p.is_empty());

        let shared_prompt = cli_prompt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.prompt.as_deref())
            .map(str::to_string);

        let mut roles = Vec::new();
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
            if name == coordinator_name {
                bail!(
                    "worker agent name '{}' collides with coordinator name '{}' in '{}' (set coordinator.name or --name to disambiguate)",
                    name,
                    coordinator_name,
                    self.path.display()
                );
            }
            let Some(prompt) = shared_prompt.clone() else {
                bail!(
                    "PROMPT is required: set 'prompt' (or an 'agents' stanza) in '{}' or pass PROMPT on the command line",
                    self.path.display()
                );
            };
            roles.push(ResolvedSwarmRole {
                name,
                command: command.to_string(),
                model: self.model.clone(),
                prompt,
                readonly: false,
                max_concurrent: 1,
                max_total: None,
                max_iterations: default_max_iterations,
            });
        } else {
            if let Some(n) = cli_name {
                validate_agent_name(n)?;
                if self.agents.len() > 1 || self.agents.first().is_some_and(|e| e.count != 1) {
                    bail!(
                        "--name cannot be used with a multi-agent 'agents' stanza in '{}'",
                        self.path.display()
                    );
                }
            }

            let mut seen_roles = BTreeSet::new();
            for entry in &self.agents {
                let role_name = match cli_name {
                    Some(override_name) => override_name.to_string(),
                    None => entry.name.clone(),
                };
                validate_agent_name(&role_name).with_context(|| {
                    format!(
                        "invalid agent role name '{}' in '{}'",
                        role_name,
                        self.path.display()
                    )
                })?;
                if role_name == coordinator_name {
                    bail!(
                        "agent role name '{}' collides with coordinator name '{}' in '{}' (rename the role or set coordinator.name)",
                        role_name,
                        coordinator_name,
                        self.path.display()
                    );
                }
                if !seen_roles.insert(role_name.clone()) {
                    bail!(
                        "duplicate agent role name '{}' in '{}' (check agents stanza)",
                        role_name,
                        self.path.display()
                    );
                }
                if entry.count == 0 {
                    bail!(
                        "agent '{}' in '{}' must have count >= 1",
                        entry.name,
                        self.path.display()
                    );
                }
                if let Some(0) = entry.max_total {
                    bail!(
                        "agent '{}' in '{}' must have max_total >= 1",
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
                let model = normalize_optional_model(entry.model.as_deref())
                    .with_context(|| {
                        format!(
                            "invalid model for agent '{}' in '{}'",
                            entry.name,
                            self.path.display()
                        )
                    })?
                    .or_else(|| self.model.clone());
                let max_iterations = entry.max_iterations.unwrap_or(default_max_iterations);
                if max_iterations == 0 {
                    bail!(
                        "agent '{}' in '{}' must have max_iterations >= 1",
                        entry.name,
                        self.path.display()
                    );
                }

                let combined_prompt = match shared_prompt.as_deref() {
                    Some(shared) if shared != role_prompt => format!(
                        "Project goal:\n{shared}\n\nRole instructions ({role_name}):\n{role_prompt}"
                    ),
                    _ => role_prompt,
                };

                roles.push(ResolvedSwarmRole {
                    name: role_name,
                    command: command.to_string(),
                    model,
                    prompt: combined_prompt,
                    readonly: entry.readonly,
                    max_concurrent: entry.count,
                    max_total: entry.max_total,
                    max_iterations,
                });
            }
        }

        let sum_role_concurrent: usize = roles.iter().map(|r| r.max_concurrent).sum();
        let max_concurrent_agents = self
            .limits
            .max_concurrent_agents
            .unwrap_or(sum_role_concurrent);

        Ok(ResolvedSwarmSpec {
            project_goal: shared_prompt,
            coordinator: ResolvedCoordinator {
                name: coordinator_name,
                command: coordinator_command.to_string(),
                model: coordinator_model,
                prompt: coordinator_prompt,
                max_iterations: coordinator_max_iterations,
            },
            limits: ResolvedSwarmLimits {
                max_concurrent_agents,
                max_total_agents: self.limits.max_total_agents,
            },
            roles,
        })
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

/// Looks for an existing project configuration file (`swarm.yaml` or `project.yaml`) directly
/// inside `dir`, preferring `swarm.yaml` if both exist.
pub fn find_project_file_in_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    let swarm_yaml = dir.join(DEFAULT_PROJECT_FILENAME);
    if swarm_yaml.is_file() {
        return Some(swarm_yaml);
    }
    let project_yaml = dir.join(LEGACY_PROJECT_FILENAME);
    if project_yaml.is_file() {
        return Some(project_yaml);
    }
    None
}

/// Resolves `swarm.yaml` inside an existing directory `dir` for commands like `ai swarm` and
/// `ai review`.
///
/// Fails with a clear error if `dir` does not exist or is not a directory.
pub fn resolve_project_file_in_dir(dir: &Path) -> Result<PathBuf> {
    if !dir.exists() {
        bail!(
            "directory '{}' does not exist (expected a directory containing '{}')",
            dir.display(),
            DEFAULT_PROJECT_FILENAME
        );
    }
    if !dir.is_dir() {
        bail!(
            "'{}' is not a directory; pass the directory containing '{}'",
            dir.display(),
            DEFAULT_PROJECT_FILENAME
        );
    }
    Ok(dir.join(DEFAULT_PROJECT_FILENAME))
}

/// Resolves the target `swarm.yaml` path inside `dir` for `ai project new <DIR>`.
///
/// Allows `dir` to not exist yet (it will be created), but fails if `dir` already exists as a
/// non-directory file.
pub fn resolve_project_file_for_create(dir: &Path) -> Result<PathBuf> {
    if dir.exists() && !dir.is_dir() {
        bail!(
            "'{}' exists and is not a directory; pass the directory where '{}' should be created",
            dir.display(),
            DEFAULT_PROJECT_FILENAME
        );
    }
    Ok(dir.join(DEFAULT_PROJECT_FILENAME))
}

/// Derives a valid agent name from `path`'s file stem (or parent directory name if the file is
/// named `swarm.yaml` or `project.yaml`), falling back to `"agent"`.
pub fn derive_agent_name(path: &Path) -> String {
    let raw_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();

    let candidate = if raw_stem.eq_ignore_ascii_case("swarm")
        || raw_stem.eq_ignore_ascii_case("project")
    {
        path.parent()
            .and_then(|p| {
                if p.as_os_str().is_empty() || p == Path::new(".") {
                    std::env::current_dir().ok()
                } else if p.file_name().is_some() {
                    Some(p.to_path_buf())
                } else {
                    fs::canonicalize(p).ok()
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
    load_project_from_str(&raw, path, home)
}

/// Parses and resolves an `ai` project YAML document from an in-memory string `raw`,
/// resolving relative `cwd` and `commdir` paths relative to `source_path`'s parent directory
/// and expanding leading `~` using `home`.
pub fn load_project_from_str(
    raw: &str,
    source_path: &Path,
    home: &Path,
) -> Result<ResolvedProject> {
    let path = source_path;
    let cfg: ProjectConfig = serde_yaml::from_str(raw)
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

    let model = normalize_optional_model(cfg.model.as_deref())
        .with_context(|| format!("invalid 'model' in project file '{}'", path.display()))?;

    let prompt = cfg
        .prompt
        .map(|p| p.replace("\r\n", "\n").trim().to_string())
        .filter(|p| !p.is_empty());

    if let Some(0) = cfg.limits.max_concurrent_agents {
        bail!(
            "invalid 'limits.max_concurrent_agents' in project file '{}': must be at least 1",
            path.display()
        );
    }
    if let Some(0) = cfg.limits.max_total_agents {
        bail!(
            "invalid 'limits.max_total_agents' in project file '{}': must be at least 1",
            path.display()
        );
    }
    if let Some(ref coord_name) = cfg.coordinator.name {
        validate_agent_name(coord_name).with_context(|| {
            format!(
                "invalid 'coordinator.name' in project file '{}'",
                path.display()
            )
        })?;
    }
    normalize_optional_model(cfg.coordinator.model.as_deref()).with_context(|| {
        format!(
            "invalid 'coordinator.model' in project file '{}'",
            path.display()
        )
    })?;
    if let Some(0) = cfg.coordinator.max_iterations {
        bail!(
            "invalid 'coordinator.max_iterations' in project file '{}': must be at least 1",
            path.display()
        );
    }
    for entry in &cfg.agents {
        normalize_optional_model(entry.model.as_deref()).with_context(|| {
            format!(
                "invalid 'model' for agent '{}' in project file '{}'",
                entry.name,
                path.display()
            )
        })?;
    }

    validate_mcp_servers(&cfg.mcp_servers, &format!("project file '{}'", path.display()))?;

    Ok(ResolvedProject {
        path: path.to_path_buf(),
        name,
        cwd,
        commdir,
        branch,
        model,
        prompt,
        agents: cfg.agents,
        limits: cfg.limits,
        coordinator: cfg.coordinator,
        mcp_servers: cfg.mcp_servers,
        sessions: cfg.sessions,
    })
}

/// Validates and normalizes an optional model identifier string from `swarm.yaml`.
///
/// Blank/whitespace-only strings normalize to `None`. Non-empty model names must not contain
/// control characters or begin with `'-'`.
pub fn normalize_optional_model(raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('-') {
        bail!("invalid model '{}': cannot start with '-'", trimmed);
    }
    if trimmed.chars().any(char::is_control) {
        bail!("invalid model '{}': cannot contain control characters", trimmed);
    }
    Ok(Some(trimmed.to_string()))
}

fn yaml_scalar(value: &str) -> String {
    let serialized = serde_yaml::to_string(value).unwrap_or_else(|_| format!("{value:?}"));
    serialized.trim_end_matches('\n').to_string()
}

fn push_yaml_text_field(out: &mut String, indent: usize, key: &str, value: &str) {
    let pad = " ".repeat(indent);
    let has_unsafe_control = value
        .chars()
        .any(|c| c.is_control() && c != '\n');
    let first_non_empty_starts_with_space = value
        .lines()
        .find(|line| !line.is_empty())
        .is_some_and(|line| line.starts_with(' '));

    if !value.is_empty()
        && !has_unsafe_control
        && !first_non_empty_starts_with_space
        && (value.contains('\n') || value.len() > 80)
    {
        let chomp = if value.ends_with('\n') { "|" } else { "|-" };
        let body = value.strip_suffix('\n').unwrap_or(value);
        out.push_str(&format!("{pad}{key}: {chomp}\n"));
        let line_pad = " ".repeat(indent + 2);
        for line in body.split('\n') {
            if line.is_empty() {
                out.push('\n');
            } else {
                out.push_str(&line_pad);
                out.push_str(line);
                out.push('\n');
            }
        }
    } else {
        out.push_str(&format!("{pad}{key}: {}\n", yaml_scalar(value)));
    }
}

/// Renders a single [`IsolateSessionRecord`] as a 2-space-indented YAML sequence item suitable
/// for placement under a top-level `sessions:` key.
pub fn render_isolate_session_yaml_item(record: &IsolateSessionRecord) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "  - timestamp: {}\n",
        yaml_scalar(&record.timestamp)
    ));
    out.push_str(&format!("    command: {}\n", yaml_scalar(&record.command)));
    if !record.args.is_empty() {
        out.push_str("    args:\n");
        for arg in &record.args {
            out.push_str(&format!("      - {}\n", yaml_scalar(arg)));
        }
    }
    if let Some(ref cid) = record.conversation_id {
        if !cid.trim().is_empty() {
            out.push_str(&format!("    conversation_id: {}\n", yaml_scalar(cid)));
        }
    }
    push_yaml_text_field(&mut out, 4, "summary", &record.summary);
    if !record.interactions.is_empty() {
        out.push_str("    interactions:\n");
        for interaction in &record.interactions {
            let kind_str = match interaction.kind {
                InteractionKind::Prompt => "prompt",
                InteractionKind::QuestionResponse => "question_response",
            };
            out.push_str(&format!("      - kind: {kind_str}\n"));
            if let Some(ref ts) = interaction.timestamp {
                if !ts.trim().is_empty() {
                    out.push_str(&format!("        timestamp: {}\n", yaml_scalar(ts)));
                }
            }
            if let Some(ref text) = interaction.text {
                push_yaml_text_field(&mut out, 8, "text", text);
            }
            if let Some(ref question) = interaction.question {
                push_yaml_text_field(&mut out, 8, "question", question);
            }
            if let Some(ref response) = interaction.response {
                push_yaml_text_field(&mut out, 8, "response", response);
            }
        }
    }
    out
}

fn is_top_level_sessions_key(line: &str) -> Option<&str> {
    let trimmed_end = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed_end.strip_prefix("sessions:")?;
    // Ensure there is no leading indentation (strip_prefix already guarantees col 0)
    // and that nothing other than whitespace, a comment, or `[]` follows.
    let without_comment = match rest.find('#') {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    Some(without_comment.trim())
}

fn is_top_level_yaml_key(line: &str) -> bool {
    let trimmed_end = line.trim_end_matches(['\r', '\n']);
    if trimmed_end.is_empty() {
        return false;
    }
    let first = trimmed_end.as_bytes()[0];
    if first.is_ascii_whitespace() || first == b'#' || first == b'-' {
        return false;
    }
    trimmed_end.contains(':')
}

/// Appends `record` to the top-level `sessions:` list of a YAML project document while preserving
/// existing comments, field ordering, and formatting.
pub fn append_isolate_session_yaml(
    existing: &str,
    record: &IsolateSessionRecord,
) -> Result<String> {
    let parsed_val: serde_yaml::Value = serde_yaml::from_str(existing)
        .context("existing project file is not valid YAML")?;
    let Some(existing_map) = parsed_val.as_mapping() else {
        bail!("existing project file must contain a YAML mapping at the top level");
    };
    let prev_count = existing_map
        .get(serde_yaml::Value::String("sessions".to_string()))
        .and_then(|v| v.as_sequence())
        .map(|s| s.len())
        .unwrap_or(0);

    let normalized = existing.replace("\r\n", "\n");
    let item_yaml = render_isolate_session_yaml_item(record);

    let lines: Vec<&str> = normalized.split('\n').collect();
    // Note: if `normalized` ends with '\n', `split('\n')` has a trailing empty element.
    let has_trailing_newline = normalized.ends_with('\n');
    let content_lines: &[&str] = if has_trailing_newline && !lines.is_empty() {
        &lines[..lines.len() - 1]
    } else {
        &lines[..]
    };

    let mut sessions_idx = None;
    let mut sessions_inline_val = "";
    for (idx, line) in content_lines.iter().enumerate() {
        if let Some(val) = is_top_level_sessions_key(line) {
            sessions_idx = Some(idx);
            sessions_inline_val = val;
            break;
        }
    }

    let updated = if let Some(start_idx) = sessions_idx {
        if sessions_inline_val == "[]" || sessions_inline_val == "null" || sessions_inline_val == "~" {
            let mut out = String::with_capacity(normalized.len() + item_yaml.len() + 32);
            for line in &content_lines[..start_idx] {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str("sessions:\n");
            out.push_str(&item_yaml);
            for line in &content_lines[start_idx + 1..] {
                out.push_str(line);
                out.push('\n');
            }
            out
        } else if sessions_inline_val.is_empty() {
            // Find the end of the `sessions:` block (before the next top-level key or EOF).
            let mut end_idx = content_lines.len();
            for (idx, line) in content_lines.iter().enumerate().skip(start_idx + 1) {
                if is_top_level_yaml_key(line) {
                    end_idx = idx;
                    break;
                }
            }
            // Insert before trailing blank/comment lines that belong to the next section.
            let mut insert_idx = end_idx;
            if end_idx < content_lines.len() {
                while insert_idx > start_idx + 1 {
                    let prev = content_lines[insert_idx - 1].trim();
                    if prev.is_empty() || prev.starts_with('#') {
                        insert_idx -= 1;
                    } else {
                        break;
                    }
                }
            } else {
                while insert_idx > start_idx + 1 && content_lines[insert_idx - 1].trim().is_empty() {
                    insert_idx -= 1;
                }
            }

            let mut out = String::with_capacity(normalized.len() + item_yaml.len() + 32);
            for line in &content_lines[..insert_idx] {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str(&item_yaml);
            for line in &content_lines[insert_idx..] {
                out.push_str(line);
                out.push('\n');
            }
            out
        } else {
            // Fallback for flow-style or non-standard inline `sessions: [...]` definitions:
            // update the parsed YAML value directly so we still produce valid YAML.
            let mut root = parsed_val.clone();
            let map = root
                .as_mapping_mut()
                .context("project file root is not a YAML mapping")?;
            let key = serde_yaml::Value::String("sessions".to_string());
            let mut sessions: Vec<IsolateSessionRecord> = match map.get(&key) {
                Some(v) => serde_yaml::from_value(v.clone())
                    .context("existing 'sessions' field has an incompatible schema")?,
                None => Vec::new(),
            };
            sessions.push(record.clone());
            map.insert(key, serde_yaml::to_value(&sessions)?);
            serde_yaml::to_string(&root)?
        }
    } else {
        let mut out = normalized;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str("sessions:\n");
        out.push_str(&item_yaml);
        out
    };

    // Validate the resulting YAML round-trips cleanly and contains our newly appended record.
    let verified: serde_yaml::Value = serde_yaml::from_str(&updated)
        .context("updated project YAML failed validation after appending session")?;
    let sessions_val = verified
        .as_mapping()
        .and_then(|m| m.get(serde_yaml::Value::String("sessions".to_string())))
        .context("updated project YAML is missing 'sessions' after append")?;
    let parsed_sessions: Vec<IsolateSessionRecord> = serde_yaml::from_value(sessions_val.clone())
        .context("updated 'sessions' list failed schema validation after append")?;
    if parsed_sessions.len() != prev_count + 1 || parsed_sessions.last() != Some(record) {
        bail!("updated 'sessions' list did not round-trip the appended session record");
    }

    Ok(updated)
}

/// Reads `path`, appends `record` under `sessions:`, and writes the updated file atomically.
pub fn append_isolate_session_to_project_file(
    path: &Path,
    record: &IsolateSessionRecord,
) -> Result<()> {
    let existing = fs::read_to_string(path)
        .with_context(|| format!("failed to read project file '{}'", path.display()))?;
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let updated = append_isolate_session_yaml(&existing, record)
        .with_context(|| format!("failed to append isolate session to '{}'", path.display()))?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project.yaml");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(
        ".{filename}.tmp-{}-{nanos}",
        std::process::id()
    ));

    let write_res = (|| -> Result<()> {
        let mut tmp_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| {
                format!(
                    "failed to create temporary file '{}' while updating '{}'",
                    tmp_path.display(),
                    path.display()
                )
            })?;
        tmp_file.write_all(updated.as_bytes()).with_context(|| {
            format!(
                "failed to write updated project YAML to '{}'",
                tmp_path.display()
            )
        })?;
        tmp_file.sync_all().ok();
        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp_path, perms);
        }
        fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to atomically replace project file '{}'",
                path.display()
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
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
    let branch_yaml = yaml_scalar(branch.unwrap_or(DEFAULT_PROJECT_BRANCH));
    let coord_name_yaml = yaml_scalar(DEFAULT_COORDINATOR_NAME);
    let coord_cmd_yaml = yaml_scalar(DEFAULT_AGENT_COMMAND);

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
            "# Run with: ai swarm <dir> <branch>   or   ai review <dir>\n",
            "\n",
            "name: {name_yaml}\n",
            "cwd: {cwd_yaml}\n",
            "commdir: {commdir_yaml}\n",
            "branch: {branch_yaml}\n",
            "# Optional default model for coordinator and worker roles (overridable per role below).\n",
            "# Standard agy models (run `agy models` for the full list):\n",
            "#   gemini-4-neon-high, gemini-4-neon-xhigh, gemini-4-neon-medium, gemini-4-neon-low,\n",
            "#   gemini-4-carbon-high, gemini-4-carbon-medium, gemini-4-carbon-low,\n",
            "#   gemini-helium-high, gemini-4-hydrogen-high,\n",
            "#   gemini-pro-orchestrator-neon, gemini-pro-orchestrator,\n",
            "#   claude-opus-5-5-high, claude-sonnet-5-5-high\n",
            "# model: gemini-4-neon-high\n",
            "prompt: |\n",
            "{prompt_block}",
            "\n",
            "# Swarm limits (communicated to the coordinator and enforced programmatically):\n",
            "limits:\n",
            "  max_concurrent_agents: 2\n",
            "  max_total_agents: 6\n",
            "\n",
            "# Coordinator agent responsible for orchestrating worker roles:\n",
            "coordinator:\n",
            "  name: {coord_name_yaml}\n",
            "  command: {coord_cmd_yaml}\n",
            "  # model: gemini-pro-orchestrator-neon\n",
            "  max_iterations: {coord_max_iterations}\n",
            "  prompt: |\n",
            "    {coord_prompt}\n",
            "\n",
            "# Agent composition: define worker roles and per-role limits managed by the coordinator.\n",
            "# `count` caps concurrent instances of each role; optional `max_total` caps total starts.\n",
            "# Remove or leave empty to run a single worker role using the top-level name and prompt.\n",
            "agents:\n",
            "  - name: coder\n",
            "    count: 1\n",
            "    # max_total: 4\n",
            "    command: agy\n",
            "    # model: gemini-4-neon-high\n",
            "    prompt: |\n",
            "      Implement the requested changes cleanly with tests, and coordinate with teammates via the comms server.\n",
            "  - name: reviewer\n",
            "    count: 1\n",
            "    # max_total: 2\n",
            "    command: agy\n",
            "    # model: gemini-4-carbon-high\n",
            "    readonly: true\n",
            "    prompt: |\n",
            "      Review teammate changes for style, logic, and security issues and share feedback via the comms server.\n",
            "\n",
            "# Optional MCP servers forwarded to all agents (including the coordinator).\n",
            "# Each server's API key is read from the named host environment variable on `ai swarm`\n",
            "# invocation and mechanically injected into container MCP config (never via the AI prompt).\n",
            "# mcp_servers:\n",
            "#   - name: remote-ssh\n",
            "#     url: http://127.0.0.1:8765/mcp\n",
            "#     api_key_env: AI_MCP_SSH_API_KEY\n",
            "#     # auth_header: Authorization   # default: Authorization\n",
            "#     # auth_prefix: \"Bearer \"       # default: \"Bearer \" for Authorization, \"\" otherwise\n",
            "#     # description: Execute commands on the remote test host via SSH\n",
        ),
        name_yaml = name_yaml,
        cwd_yaml = cwd_yaml,
        commdir_yaml = commdir_yaml,
        branch_yaml = branch_yaml,
        prompt_block = prompt_block,
        coord_name_yaml = coord_name_yaml,
        coord_cmd_yaml = coord_cmd_yaml,
        coord_max_iterations = DEFAULT_COORDINATOR_MAX_ITERATIONS,
        coord_prompt = DEFAULT_COORDINATOR_PROMPT,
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
