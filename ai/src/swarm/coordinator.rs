use crate::isolate::config::{Config, WorkdirAccess};
use crate::isolate::runner::{
    build_invocation, CancelToken, HostContext, Invocation, InvocationOverrides, RunOutput,
    COMMS_SOCKET_CONTAINER_PATH,
};
use crate::mcp::{render_mcp_prompt_section, McpServerPromptInfo};
use crate::project::{ResolvedSwarmRole, ResolvedSwarmSpec};
use crate::swarm::git::{SwarmGitGuard, SwarmGitPlan, WorktreeInspector};
use crate::swarm::{
    build_agent_command_args_with_model, extract_tag, log_multiline_field_with_prefix,
    non_empty_multiline, normalize_multiline, parse_bool_str, render_comms_prompt_section,
    run_agent_loop_managed_with_log_and_tracker, single_line_preview, strip_code_fence,
    truncate_utf8, validate_agent_command, validate_agent_name, AgentLoopOutcome, AgentOptions,
    StatusBlockLineFilter, SyncPrefixedWriter,
};
use crate::usage::{
    AgentStreamLine, AgyStreamParser, InvocationOutcomeStatus, SwarmTokenReport, TokenUsageTracker,
};
use anyhow::{bail, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ScopedJoinHandle;
use std::time::Instant;

const MAX_COORDINATOR_SECTION_BYTES: usize = 4096;
const COORDINATOR_STATUS_OPEN_TAG: &str = "<ai_coordinator_status>";
const COORDINATOR_STATUS_CLOSE_TAG: &str = "</ai_coordinator_status>";

/// Request emitted by the coordinator to start a new worker agent instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartAgentRequest {
    pub role: String,
    pub name: Option<String>,
    pub task: Option<String>,
    pub max_iterations: Option<usize>,
}

/// A validated, limit-checked worker launch approved by [`SwarmLimitEnforcer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedAgentStart {
    pub name: String,
    pub role: String,
    pub command: String,
    pub model: Option<String>,
    pub prompt: String,
    pub readonly: bool,
    pub max_iterations: usize,
}

/// Reason why [`SwarmLimitEnforcer`] rejected a coordinator start request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitViolation {
    UnknownRole {
        role: String,
        allowed_roles: Vec<String>,
    },
    GlobalTotalLimitReached {
        started: usize,
        limit: usize,
    },
    RoleTotalLimitReached {
        role: String,
        started: usize,
        limit: usize,
    },
    GlobalConcurrentLimitReached {
        active: usize,
        limit: usize,
    },
    RoleConcurrentLimitReached {
        role: String,
        active: usize,
        limit: usize,
    },
    InvalidAgentName {
        name: String,
        reason: String,
    },
    ReservedAgentName {
        name: String,
    },
    DuplicateAgentName {
        name: String,
    },
    InvalidMaxIterations {
        requested: usize,
    },
    MaxIterationsExceeded {
        role: String,
        requested: usize,
        limit: usize,
    },
}

impl fmt::Display for LimitViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LimitViolation::UnknownRole {
                role,
                allowed_roles,
            } => write!(
                f,
                "unknown role '{}' (allowed roles: {})",
                role,
                allowed_roles.join(", ")
            ),
            LimitViolation::GlobalTotalLimitReached { started, limit } => write!(
                f,
                "global total agent limit reached ({started}/{limit} total agents already started)"
            ),
            LimitViolation::RoleTotalLimitReached {
                role,
                started,
                limit,
            } => write!(
                f,
                "per-role total limit reached for role '{}' ({started}/{limit} total started)",
                role
            ),
            LimitViolation::GlobalConcurrentLimitReached { active, limit } => write!(
                f,
                "global concurrent agent limit reached ({active}/{limit} active; stop or wait for a running agent first)"
            ),
            LimitViolation::RoleConcurrentLimitReached {
                role,
                active,
                limit,
            } => write!(
                f,
                "per-role concurrent limit reached for role '{}' ({active}/{limit} active; stop or wait for an existing '{}' agent first)",
                role, role
            ),
            LimitViolation::InvalidAgentName { name, reason } => {
                write!(f, "invalid agent name '{}': {}", name, reason)
            }
            LimitViolation::ReservedAgentName { name } => {
                write!(
                    f,
                    "agent name '{}' is reserved for the coordinator",
                    name
                )
            }
            LimitViolation::DuplicateAgentName { name } => {
                write!(
                    f,
                    "agent name '{}' was already used in this swarm run (choose a fresh name or omit 'name')",
                    name
                )
            }
            LimitViolation::InvalidMaxIterations { requested } => {
                write!(
                    f,
                    "invalid max_iterations {}: must be at least 1",
                    requested
                )
            }
            LimitViolation::MaxIterationsExceeded {
                role,
                requested,
                limit,
            } => write!(
                f,
                "requested max_iterations {} exceeds project limit {} for role '{}'",
                requested, limit, role
            ),
        }
    }
}

/// Point-in-time usage vs limit snapshot for a single role, communicated to the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleUsageSnapshot {
    pub name: String,
    pub command: String,
    pub model: Option<String>,
    pub readonly: bool,
    pub prompt: String,
    pub active: usize,
    pub max_concurrent: usize,
    pub started: usize,
    pub max_total: Option<usize>,
    pub max_iterations: usize,
}

/// Point-in-time global and per-role usage vs project limits, communicated to the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitUsageSnapshot {
    pub active_total: usize,
    pub max_concurrent_agents: usize,
    pub total_started: usize,
    pub max_total_agents: Option<usize>,
    pub roles: Vec<RoleUsageSnapshot>,
}

/// Programmatic, host-side limit enforcer completely independent of the coordinator agent.
///
/// Every worker launch must reserve a slot through [`SwarmLimitEnforcer::try_reserve_start`],
/// guaranteeing the coordinator cannot exceed project-file concurrency, total-spawn, role,
/// readonly, command, or iteration caps regardless of what it outputs.
#[derive(Debug, Clone)]
pub struct SwarmLimitEnforcer {
    coordinator_name: String,
    max_concurrent_agents: usize,
    max_total_agents: Option<usize>,
    role_order: Vec<String>,
    roles: BTreeMap<String, ResolvedSwarmRole>,
    active_total: usize,
    total_started: usize,
    active_by_role: BTreeMap<String, usize>,
    started_by_role: BTreeMap<String, usize>,
    used_names: BTreeSet<String>,
    next_seq_by_role: BTreeMap<String, usize>,
}

impl SwarmLimitEnforcer {
    /// Creates a new limit enforcer from a validated [`ResolvedSwarmSpec`].
    pub fn new(spec: &ResolvedSwarmSpec) -> Self {
        let mut roles = BTreeMap::new();
        let mut role_order = Vec::with_capacity(spec.roles.len());
        let mut active_by_role = BTreeMap::new();
        let mut started_by_role = BTreeMap::new();
        for role in &spec.roles {
            role_order.push(role.name.clone());
            roles.insert(role.name.clone(), role.clone());
            active_by_role.insert(role.name.clone(), 0);
            started_by_role.insert(role.name.clone(), 0);
        }
        let mut used_names = BTreeSet::new();
        used_names.insert(spec.coordinator.name.clone());

        Self {
            coordinator_name: spec.coordinator.name.clone(),
            max_concurrent_agents: spec.limits.max_concurrent_agents,
            max_total_agents: spec.limits.max_total_agents,
            role_order,
            roles,
            active_total: 0,
            total_started: 0,
            active_by_role,
            started_by_role,
            used_names,
            next_seq_by_role: BTreeMap::new(),
        }
    }

    /// Validates `req` against all project limits and atomically reserves a running slot.
    pub fn try_reserve_start(
        &mut self,
        req: &StartAgentRequest,
    ) -> std::result::Result<ApprovedAgentStart, LimitViolation> {
        let role_key = req.role.trim();
        let Some(role_spec) = self.roles.get(role_key).cloned() else {
            return Err(LimitViolation::UnknownRole {
                role: req.role.clone(),
                allowed_roles: self.role_order.clone(),
            });
        };

        if let Some(limit) = self.max_total_agents {
            if self.total_started >= limit {
                return Err(LimitViolation::GlobalTotalLimitReached {
                    started: self.total_started,
                    limit,
                });
            }
        }

        let role_started = self.started_by_role.get(role_key).copied().unwrap_or(0);
        if let Some(limit) = role_spec.max_total {
            if role_started >= limit {
                return Err(LimitViolation::RoleTotalLimitReached {
                    role: role_spec.name.clone(),
                    started: role_started,
                    limit,
                });
            }
        }

        if self.active_total >= self.max_concurrent_agents {
            return Err(LimitViolation::GlobalConcurrentLimitReached {
                active: self.active_total,
                limit: self.max_concurrent_agents,
            });
        }

        let role_active = self.active_by_role.get(role_key).copied().unwrap_or(0);
        if role_active >= role_spec.max_concurrent {
            return Err(LimitViolation::RoleConcurrentLimitReached {
                role: role_spec.name.clone(),
                active: role_active,
                limit: role_spec.max_concurrent,
            });
        }

        let max_iterations = match req.max_iterations {
            Some(0) => return Err(LimitViolation::InvalidMaxIterations { requested: 0 }),
            Some(requested) if requested > role_spec.max_iterations => {
                return Err(LimitViolation::MaxIterationsExceeded {
                    role: role_spec.name.clone(),
                    requested,
                    limit: role_spec.max_iterations,
                });
            }
            Some(requested) => requested,
            None => role_spec.max_iterations,
        };

        let agent_name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(requested_name) => {
                if let Err(err) = validate_agent_name(requested_name) {
                    return Err(LimitViolation::InvalidAgentName {
                        name: requested_name.to_string(),
                        reason: err.to_string(),
                    });
                }
                if requested_name == self.coordinator_name {
                    return Err(LimitViolation::ReservedAgentName {
                        name: requested_name.to_string(),
                    });
                }
                if self.used_names.contains(requested_name) {
                    return Err(LimitViolation::DuplicateAgentName {
                        name: requested_name.to_string(),
                    });
                }
                requested_name.to_string()
            }
            None => self.allocate_auto_name(&role_spec.name),
        };

        let prompt = match req
            .task
            .as_deref()
            .map(|t| t.replace("\r\n", "\n").trim().to_string())
            .filter(|t| !t.is_empty())
        {
            Some(task) => format!("{}\n\nCoordinator assignment:\n{}", role_spec.prompt, task),
            None => role_spec.prompt.clone(),
        };

        self.active_total += 1;
        self.total_started += 1;
        *self.active_by_role.entry(role_spec.name.clone()).or_insert(0) += 1;
        *self
            .started_by_role
            .entry(role_spec.name.clone())
            .or_insert(0) += 1;
        self.used_names.insert(agent_name.clone());

        Ok(ApprovedAgentStart {
            name: agent_name,
            role: role_spec.name,
            command: role_spec.command,
            model: role_spec.model,
            prompt,
            readonly: role_spec.readonly,
            max_iterations,
        })
    }

    fn allocate_auto_name(&mut self, role: &str) -> String {
        let entry = self.next_seq_by_role.entry(role.to_string()).or_insert(0);
        loop {
            *entry += 1;
            let candidate = format!("{role}-{}", *entry);
            if !self.used_names.contains(&candidate) {
                return candidate;
            }
        }
    }

    /// Releases the active concurrency slot for `role` when an agent exits.
    ///
    /// Lifetime `total_started`, per-role `started_by_role`, and `used_names` are intentionally
    /// retained so total-spawn limits and unique branch names remain enforced.
    pub fn release_active(&mut self, role: &str) {
        self.active_total = self.active_total.saturating_sub(1);
        if let Some(cnt) = self.active_by_role.get_mut(role) {
            *cnt = cnt.saturating_sub(1);
        }
    }

    /// Rolls back a reservation if launching the worker's worktree failed before execution began.
    pub fn rollback_failed_launch(&mut self, role: &str, name: &str) {
        self.release_active(role);
        self.total_started = self.total_started.saturating_sub(1);
        if let Some(cnt) = self.started_by_role.get_mut(role) {
            *cnt = cnt.saturating_sub(1);
        }
        self.used_names.remove(name);
    }

    /// Returns the number of currently active worker agents across all roles.
    pub fn active_total(&self) -> usize {
        self.active_total
    }

    /// Returns the total number of worker agents started across this swarm run.
    pub fn total_started(&self) -> usize {
        self.total_started
    }

    /// Captures a point-in-time usage vs limits snapshot for communicating to the coordinator.
    pub fn usage_snapshot(&self) -> LimitUsageSnapshot {
        let roles = self
            .role_order
            .iter()
            .filter_map(|name| self.roles.get(name))
            .map(|r| RoleUsageSnapshot {
                name: r.name.clone(),
                command: r.command.clone(),
                model: r.model.clone(),
                readonly: r.readonly,
                prompt: r.prompt.clone(),
                active: self.active_by_role.get(&r.name).copied().unwrap_or(0),
                max_concurrent: r.max_concurrent,
                started: self.started_by_role.get(&r.name).copied().unwrap_or(0),
                max_total: r.max_total,
                max_iterations: r.max_iterations,
            })
            .collect();

        LimitUsageSnapshot {
            active_total: self.active_total,
            max_concurrent_agents: self.max_concurrent_agents,
            total_started: self.total_started,
            max_total_agents: self.max_total_agents,
            roles,
        }
    }
}

/// Lifecycle action requested by the coordinator agent at the end of a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorAction {
    Start(StartAgentRequest),
    Stop {
        agent: String,
        reason: Option<String>,
    },
}

/// How the coordinator requests the host supervisor to wait after processing a turn's actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorWaitMode {
    /// Wait until at least one running worker completes, fails, or stops.
    Any,
    /// Wait until all currently running workers reach a terminal state.
    All,
    /// Wait until any running worker finishes an iteration or reaches a terminal state.
    Step,
    /// Do not block; proceed immediately to the next coordinator turn.
    None,
}

/// Parsed `<ai_coordinator_status>` block emitted by the coordinator agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorStatus {
    pub done: bool,
    pub summary: String,
    pub actions: Vec<CoordinatorAction>,
    pub wait: Option<CoordinatorWaitMode>,
    pub next_steps: Option<String>,
}

/// Detailed parse outcome for `<ai_coordinator_status>` so syntax errors in `<actions>` can be
/// reported back to the coordinator cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorStatusParse {
    Found(CoordinatorStatus),
    Missing,
    Invalid(String),
}

#[derive(Debug, Deserialize)]
struct RawActionItem {
    #[serde(alias = "type")]
    action: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default, alias = "prompt")]
    task: Option<String>,
    #[serde(default)]
    max_iterations: Option<usize>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YamlCoordinatorStatus {
    done: bool,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    actions: Vec<RawActionItem>,
    #[serde(default)]
    wait: Option<String>,
    #[serde(default)]
    next_steps: Option<String>,
}

fn convert_raw_actions(raw_items: Vec<RawActionItem>) -> std::result::Result<Vec<CoordinatorAction>, String> {
    let mut actions = Vec::with_capacity(raw_items.len());
    for (idx, item) in raw_items.into_iter().enumerate() {
        let kind = item.action.trim().to_ascii_lowercase();
        match kind.as_str() {
            "start" | "spawn" => {
                let role = item
                    .role
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "action #{}: 'start' action is missing required 'role' field",
                            idx + 1
                        )
                    })?
                    .to_string();
                let name = item
                    .name
                    .or(item.agent)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let task = item.task.and_then(|s| non_empty_multiline(&s));
                actions.push(CoordinatorAction::Start(StartAgentRequest {
                    role,
                    name,
                    task,
                    max_iterations: item.max_iterations,
                }));
            }
            "stop" | "kill" | "cancel" => {
                let agent = item
                    .agent
                    .or(item.name)
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "action #{}: 'stop' action is missing required 'agent' field",
                            idx + 1
                        )
                    })?
                    .to_string();
                let reason = item.reason.and_then(|s| non_empty_multiline(&s));
                actions.push(CoordinatorAction::Stop { agent, reason });
            }
            other => {
                return Err(format!(
                    "action #{}: unsupported action '{}' (expected 'start' or 'stop')",
                    idx + 1,
                    other
                ));
            }
        }
    }
    Ok(actions)
}

fn parse_wait_mode(raw: &str) -> std::result::Result<Option<CoordinatorWaitMode>, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.as_str() {
        "any" => Ok(Some(CoordinatorWaitMode::Any)),
        "all" => Ok(Some(CoordinatorWaitMode::All)),
        "step" | "iteration" => Ok(Some(CoordinatorWaitMode::Step)),
        "none" | "no" | "false" => Ok(Some(CoordinatorWaitMode::None)),
        other => Err(format!(
            "unsupported <wait> value '{}' (expected 'any', 'all', 'step', or 'none')",
            other
        )),
    }
}

/// Parses the final `<ai_coordinator_status>...</ai_coordinator_status>` block with detailed
/// error reporting for invalid action or wait specifications.
pub fn parse_coordinator_status_detailed(output: &str) -> CoordinatorStatusParse {
    let Some(close_idx) = output.rfind(COORDINATOR_STATUS_CLOSE_TAG) else {
        return CoordinatorStatusParse::Missing;
    };
    let before_close = &output[..close_idx];
    let Some(open_idx) = before_close.rfind(COORDINATOR_STATUS_OPEN_TAG) else {
        return CoordinatorStatusParse::Missing;
    };
    let body = &before_close[open_idx + COORDINATOR_STATUS_OPEN_TAG.len()..];

    if let Some(done_raw) = extract_tag(body, "done") {
        let Some(done) = parse_bool_str(&done_raw) else {
            return CoordinatorStatusParse::Invalid(format!(
                "invalid <done> value '{}' (expected true or false)",
                done_raw.trim()
            ));
        };
        let summary = extract_tag(body, "summary")
            .map(|s| normalize_multiline(&s))
            .unwrap_or_default();
        let next_steps = extract_tag(body, "next_steps").and_then(|s| non_empty_multiline(&s));
        let wait = match extract_tag(body, "wait") {
            Some(raw) => match parse_wait_mode(&raw) {
                Ok(w) => w,
                Err(e) => return CoordinatorStatusParse::Invalid(e),
            },
            None => None,
        };
        let actions = match extract_tag(body, "actions") {
            Some(raw) => {
                let cleaned = strip_code_fence(raw.trim()).trim();
                if cleaned.is_empty() || cleaned == "[]" || cleaned.eq_ignore_ascii_case("none") {
                    Vec::new()
                } else {
                    match serde_yaml::from_str::<Vec<RawActionItem>>(cleaned) {
                        Ok(items) => match convert_raw_actions(items) {
                            Ok(a) => a,
                            Err(e) => return CoordinatorStatusParse::Invalid(e),
                        },
                        Err(e) => {
                            return CoordinatorStatusParse::Invalid(format!(
                                "failed to parse YAML inside <actions>: {e}"
                            ));
                        }
                    }
                }
            }
            None => Vec::new(),
        };

        return CoordinatorStatusParse::Found(CoordinatorStatus {
            done,
            summary,
            actions,
            wait,
            next_steps,
        });
    }

    // Fallback: allow pure YAML inside <ai_coordinator_status>.
    let yaml_body = strip_code_fence(body.trim());
    let parsed: YamlCoordinatorStatus = match serde_yaml::from_str(yaml_body) {
        Ok(p) => p,
        Err(e) => {
            return CoordinatorStatusParse::Invalid(format!(
                "failed to parse <ai_coordinator_status> block: {e}"
            ));
        }
    };
    let actions = match convert_raw_actions(parsed.actions) {
        Ok(a) => a,
        Err(e) => return CoordinatorStatusParse::Invalid(e),
    };
    let wait = match parsed.wait {
        Some(raw) => match parse_wait_mode(&raw) {
            Ok(w) => w,
            Err(e) => return CoordinatorStatusParse::Invalid(e),
        },
        None => None,
    };

    CoordinatorStatusParse::Found(CoordinatorStatus {
        done: parsed.done,
        summary: normalize_multiline(&parsed.summary),
        actions,
        wait,
        next_steps: parsed.next_steps.and_then(|s| non_empty_multiline(&s)),
    })
}

/// Parses the final `<ai_coordinator_status>...</ai_coordinator_status>` block from stdout.
pub fn parse_coordinator_status(output: &str) -> Option<CoordinatorStatus> {
    match parse_coordinator_status_detailed(output) {
        CoordinatorStatusParse::Found(status) => Some(status),
        CoordinatorStatusParse::Missing | CoordinatorStatusParse::Invalid(_) => None,
    }
}

/// Lifecycle state of a worker agent managed by the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedAgentState {
    Running,
    Completed {
        iterations_run: usize,
        summary: String,
        commit_message: String,
    },
    Stopped {
        iterations_run: usize,
        summary: String,
        reason: Option<String>,
    },
    Failed {
        iterations_run: usize,
        error: String,
    },
}

/// Snapshot of a managed worker agent reported to the coordinator and returned at swarm completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAgentSummary {
    pub name: String,
    pub role: String,
    pub command: String,
    pub readonly: bool,
    pub branch: Option<String>,
    pub commits_ahead: usize,
    pub max_iterations: usize,
    pub current_iteration: usize,
    pub last_summary: Option<String>,
    pub last_next_steps: Option<String>,
    pub state: ManagedAgentState,
}

/// Final outcome of a coordinator-managed `ai swarm` run.
#[derive(Debug, Clone, PartialEq)]
pub struct CoordinatedSwarmResult {
    pub coordinator_name: String,
    pub coordinator_iterations: usize,
    pub coordinator_summary: String,
    pub agents: Vec<ManagedAgentSummary>,
    pub limit_rejections: Vec<String>,
    pub token_report: SwarmTokenReport,
}

/// Options for running a coordinator-managed swarm.
#[derive(Debug, Clone)]
pub struct CoordinatedSwarmOptions {
    pub spec: ResolvedSwarmSpec,
    pub comms_socket_dir: PathBuf,
    pub base_overrides: InvocationOverrides,
}

/// Context used to render a single coordinator iteration prompt.
#[derive(Debug, Clone)]
pub struct CoordinatorPromptContext<'a> {
    pub coordinator_name: &'a str,
    pub coordinator_extra_prompt: Option<&'a str>,
    pub project_goal: Option<&'a str>,
    pub base_commit_short: &'a str,
    pub target_branch: Option<&'a str>,
    pub mcp_servers: &'a [McpServerPromptInfo],
    pub limits: &'a LimitUsageSnapshot,
    pub agents: &'a [ManagedAgentSummary],
    pub iteration: usize,
    pub max_iterations: usize,
    pub previous_summary: Option<&'a str>,
    pub previous_next_steps: Option<&'a str>,
    pub action_feedback: &'a [String],
    pub orchestrator_note: Option<&'a str>,
}

/// Formats a concise one-line summary of the project's enforced swarm limits.
pub fn format_swarm_limits_summary(spec: &ResolvedSwarmSpec) -> String {
    let total_desc = match spec.limits.max_total_agents {
        Some(n) => format!("max_total={n}"),
        None => "max_total=unlimited".to_string(),
    };
    let role_parts: Vec<String> = spec
        .roles
        .iter()
        .map(|r| {
            let mut details = vec![format!("max_concurrent={}", r.max_concurrent)];
            if let Some(mt) = r.max_total {
                details.push(format!("max_total={mt}"));
            }
            details.push(format!("max_iter={}", r.max_iterations));
            if r.readonly {
                details.push("readonly".to_string());
            }
            format!("{}({})", r.name, details.join(", "))
        })
        .collect();
    format!(
        "max_concurrent={}, {}; roles: {}",
        spec.limits.max_concurrent_agents,
        total_desc,
        role_parts.join(", ")
    )
}

/// Renders the autonomous coordinator prompt for a single turn, communicating project limits,
/// available roles, current worker states, and the required `<ai_coordinator_status>` schema.
pub fn build_coordinator_prompt(pctx: &CoordinatorPromptContext<'_>) -> String {
    let mut out = format!(
        "You are the swarm coordinator agent (`{name}`) running inside a read-only isolated container.\n\
         Your responsibility is to manage the lifetime of worker agents — starting and stopping them as appropriate within the project file limits — to accomplish the project goal.\n\n",
        name = pctx.coordinator_name
    );

    let known_teammates: Vec<String> = pctx.agents.iter().map(|a| a.name.clone()).collect();
    out.push_str(&render_comms_prompt_section(
        pctx.coordinator_name,
        &known_teammates,
    ));

    out.push_str("## Git & Workspace Context\n");
    out.push_str(&format!(
        "- Your repository mount is **read-only** at base commit `{}`.\n\
         - Do NOT attempt to edit files or commit directly; delegate file edits to writable worker roles.\n\
         - Writable workers each run in an isolated git worktree/branch (`swarm/<run-id>/<agent-name>`) sharing `.git`, so you can inspect their commits at any time with `git log {base}..<branch>`, `git diff {base}..<branch>`, and `git show <sha>`.\n",
        pctx.base_commit_short,
        base = pctx.base_commit_short,
    ));
    if let Some(target) = pctx.target_branch {
        out.push_str(&format!(
            "- When you finish (`<done>true</done>`), all **completed** writable worker branches with commits will be merged into `{target}` automatically. Stopped or failed worker branches are NOT merged into `{target}`.\n"
        ));
    }
    out.push('\n');

    if !pctx.mcp_servers.is_empty() {
        out.push_str(&render_mcp_prompt_section(pctx.mcp_servers));
    }

    if let Some(goal) = pctx.project_goal.filter(|g| !g.trim().is_empty()) {
        out.push_str("## Project Goal\n");
        out.push_str(goal.trim());
        out.push_str("\n\n");
    }

    if let Some(extra) = pctx
        .coordinator_extra_prompt
        .filter(|s| !s.trim().is_empty())
    {
        out.push_str("## Coordinator Instructions\n");
        out.push_str(extra.trim());
        out.push_str("\n\n");
    }

    out.push_str("## Project Limits & Available Worker Roles\n");
    out.push_str(
        "The following limits come from the project file. They are **programmatically enforced** by the host orchestrator independent of you — any action that would exceed them will be rejected:\n",
    );
    out.push_str(&format!(
        "- Global concurrent worker limit: `{}/{}` currently running\n",
        pctx.limits.active_total, pctx.limits.max_concurrent_agents
    ));
    match pctx.limits.max_total_agents {
        Some(limit) => out.push_str(&format!(
            "- Global total worker starts limit: `{}/{}` started so far\n",
            pctx.limits.total_started, limit
        )),
        None => out.push_str(&format!(
            "- Global total worker starts limit: unlimited ({} started so far)\n",
            pctx.limits.total_started
        )),
    }
    out.push_str("\nAvailable roles:\n");
    for role in &pctx.limits.roles {
        let access = if role.readonly {
            "read-only"
        } else {
            "writable (isolated git worktree/branch)"
        };
        let total_str = match role.max_total {
            Some(max_t) => format!("{}/{}", role.started, max_t),
            None => format!("{} started (no per-role total cap)", role.started),
        };
        let model_line = match role.model.as_deref() {
            Some(m) => format!("  - model: `{m}`\n"),
            None => String::new(),
        };
        out.push_str(&format!(
            "- Role `{}`:\n  - access: {}\n  - command: `{}`\n{}  - concurrent limit: `{}/{}` running\n  - total starts: `{}`\n  - max_iterations per instance: `{}`\n  - role prompt: {}\n",
            role.name,
            access,
            role.command,
            model_line,
            role.active,
            role.max_concurrent,
            total_str,
            role.max_iterations,
            single_line_preview(&role.prompt, 400),
        ));
    }
    out.push('\n');

    out.push_str("## Current Worker Agents\n");
    if pctx.agents.is_empty() {
        out.push_str("(no worker agents have been started yet)\n\n");
    } else {
        for a in pctx.agents {
            let state_desc = match &a.state {
                ManagedAgentState::Running => format!(
                    "RUNNING (iteration {}/{})",
                    a.current_iteration, a.max_iterations
                ),
                ManagedAgentState::Completed { iterations_run, .. } => {
                    format!("COMPLETED in {iterations_run} iteration(s)")
                }
                ManagedAgentState::Stopped {
                    iterations_run,
                    reason,
                    ..
                } => match reason {
                    Some(r) => format!("STOPPED after {iterations_run} iteration(s) (reason: {r})"),
                    None => format!("STOPPED after {iterations_run} iteration(s)"),
                },
                ManagedAgentState::Failed {
                    iterations_run,
                    error,
                } => format!(
                    "FAILED after {iterations_run} iteration(s): {}",
                    single_line_preview(error, 200)
                ),
            };
            let branch_desc = match &a.branch {
                Some(b) => format!("branch `{b}` ({} commit(s) ahead of base)", a.commits_ahead),
                None => "read-only".to_string(),
            };
            out.push_str(&format!(
                "- `{}` (role `{}`): {} | {}\n",
                a.name, a.role, state_desc, branch_desc
            ));
            if let Some(summary) = a.last_summary.as_deref().filter(|s| !s.trim().is_empty()) {
                out.push_str(&format!(
                    "  - last summary: {}\n",
                    single_line_preview(summary, 300)
                ));
            }
            if matches!(a.state, ManagedAgentState::Running) {
                if let Some(next) = a
                    .last_next_steps
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    out.push_str(&format!(
                        "  - next steps: {}\n",
                        single_line_preview(next, 240)
                    ));
                }
            }
        }
        out.push('\n');
    }

    out.push_str(&format!(
        "## Coordinator Iteration\nIteration {} of {}.\n\n",
        pctx.iteration, pctx.max_iterations
    ));

    if pctx.iteration > 1 {
        out.push_str("## Context From Previous Turn\n");
        if let Some(summary) = pctx.previous_summary.filter(|s| !s.trim().is_empty()) {
            out.push_str("Previous summary:\n");
            out.push_str(&truncate_utf8(
                summary.trim(),
                MAX_COORDINATOR_SECTION_BYTES,
            ));
            out.push_str("\n\n");
        }
        if let Some(next) = pctx.previous_next_steps.filter(|s| !s.trim().is_empty()) {
            out.push_str("Remaining next steps:\n");
            out.push_str(&truncate_utf8(next.trim(), MAX_COORDINATOR_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if !pctx.action_feedback.is_empty() {
            out.push_str("Results of previous turn's actions:\n");
            for item in pctx.action_feedback {
                out.push_str(&format!("- {item}\n"));
            }
            out.push('\n');
        }
        if let Some(note) = pctx.orchestrator_note.filter(|s| !s.trim().is_empty()) {
            out.push_str("Orchestrator note:\n");
            out.push_str(&truncate_utf8(note.trim(), MAX_COORDINATOR_SECTION_BYTES));
            out.push_str("\n\n");
        }
    }

    out.push_str(
        "## Coordination Rules\n\
         1. Only start roles listed under **Available roles** above, and stay within both per-role and global limits.\n\
         2. Use `start` actions to launch workers with focused `task` instructions (optional custom `name` and `max_iterations` <= role limit).\n\
         3. Use `stop` actions to terminate a running worker that is stuck, redundant, or off-track (actions execute in order, so stopping an agent frees its concurrent slot for a subsequent `start` in the same turn).\n\
         4. Use `comms` (`comms list`, `comms send`) and `git log`/`git diff` to monitor progress and coordinate between workers.\n\
         5. Choose `<wait>` to control when you wake up next while workers are running:\n\
            - `any` (default): wake up as soon as any running worker completes, fails, or stops.\n\
            - `all`: wait until all currently running workers finish.\n\
            - `step`: wake up after any running worker finishes a single iteration (useful to inspect progress and stop misbehaving workers early).\n\
            - `none`: proceed to your next turn immediately without waiting.\n\
         6. Only set `<done>true</done>` once the project goal is satisfied and no worker agents remain running (either wait for them to finish or stop them in `<actions>` first).\n\n\
         ## Required Final Status Block\n\
         End your response with the following exact tag structure so the orchestrator can parse your decisions:\n\
         <ai_coordinator_status>\n\
         <done>true or false</done>\n\
         <summary>\n\
         Concise summary of what you observed and decided on this turn.\n\
         </summary>\n\
         <actions>\n\
         # Optional YAML list of lifecycle actions (leave empty or `[]` if none):\n\
         # - action: start\n\
         #   role: coder\n\
         #   name: coder-1        # optional\n\
         #   task: Specific task assignment for this worker.\n\
         #   max_iterations: 5    # optional, must not exceed role limit\n\
         # - action: stop\n\
         #   agent: coder-1\n\
         #   reason: Why this agent is being stopped.\n\
         </actions>\n\
         <wait>any</wait>\n\
         <next_steps>\n\
         Plan for your next turn (leave empty if done is true).\n\
         </next_steps>\n\
         </ai_coordinator_status>\n",
    );

    out
}

/// Returns `InvocationOverrides` wired for the read-only coordinator container.
pub fn effective_coordinator_overrides(
    opts: &CoordinatedSwarmOptions,
    git_plan: &SwarmGitPlan,
) -> InvocationOverrides {
    let mut effective = opts.base_overrides.clone();
    effective.workdir_access = Some(WorkdirAccess::ReadOnly);
    effective.comms_socket_dir = Some(opts.comms_socket_dir.clone());
    effective
        .extra_mounts
        .extend(git_plan.extra_mounts_for_readonly_root());
    effective.extra_env.insert(
        "ISOLATE_COMMS_SOCKET".to_string(),
        COMMS_SOCKET_CONTAINER_PATH.to_string(),
    );
    effective.extra_env.insert(
        "ISOLATE_AGENT_NAME".to_string(),
        opts.spec.coordinator.name.clone(),
    );
    effective
        .extra_env
        .insert("ISOLATE_SWARM_ROLE".to_string(), "coordinator".to_string());
    effective.extra_env.insert(
        "ISOLATE_SWARM_BASE".to_string(),
        git_plan.repo.base_head.clone(),
    );
    if let Some(target) = &git_plan.target_branch {
        effective
            .extra_env
            .insert("ISOLATE_SWARM_TARGET_BRANCH".to_string(), target.clone());
    }
    effective
}

/// Builds the container `Invocation` for the coordinator's first iteration (also used by `--dry-run`).
pub fn build_first_coordinator_invocation(
    config: &Config,
    opts: &CoordinatedSwarmOptions,
    git_plan: &SwarmGitPlan,
    ctx: &HostContext,
) -> Result<Invocation> {
    validate_agent_command(&opts.spec.coordinator.command)?;
    validate_agent_name(&opts.spec.coordinator.name)?;

    let mut container_ctx = ctx.clone();
    container_ctx.cwd = git_plan.readonly_root.clone();
    container_ctx.is_tty = false;

    let enforcer = SwarmLimitEnforcer::new(&opts.spec);
    let limits_snapshot = enforcer.usage_snapshot();
    let prompt = build_coordinator_prompt(&CoordinatorPromptContext {
        coordinator_name: &opts.spec.coordinator.name,
        coordinator_extra_prompt: opts.spec.coordinator.prompt.as_deref(),
        project_goal: opts.spec.project_goal.as_deref(),
        base_commit_short: &git_plan.repo.base_head_short,
        target_branch: git_plan.target_branch.as_deref(),
        mcp_servers: &opts.base_overrides.mcp_servers,
        limits: &limits_snapshot,
        agents: &[],
        iteration: 1,
        max_iterations: opts.spec.coordinator.max_iterations,
        previous_summary: None,
        previous_next_steps: None,
        action_feedback: &[],
        orchestrator_note: None,
    });
    let cmd_args = build_agent_command_args_with_model(
        &opts.spec.coordinator.command,
        opts.spec.coordinator.model.as_deref(),
        &prompt,
    )?;
    let overrides = effective_coordinator_overrides(opts, git_plan);
    build_invocation(
        config,
        &opts.spec.coordinator.command,
        &cmd_args,
        &overrides,
        &container_ctx,
    )
}

struct ManagedAgentEntry {
    name: String,
    role: String,
    command: String,
    readonly: bool,
    branch: Option<String>,
    max_iterations: usize,
    current_iteration: usize,
    last_summary: Option<String>,
    last_next_steps: Option<String>,
    stop_reason: Option<String>,
    state: ManagedAgentState,
    cancel_token: Arc<CancelToken>,
}

struct SupervisorState {
    enforcer: SwarmLimitEnforcer,
    order: Vec<String>,
    agents: BTreeMap<String, ManagedAgentEntry>,
    event_seq: u64,
    terminal_seq: u64,
}

impl SupervisorState {
    fn snapshot_agents(&self, git_plan: &SwarmGitPlan) -> Vec<ManagedAgentSummary> {
        self.order
            .iter()
            .filter_map(|name| self.agents.get(name))
            .map(|entry| {
                let commits_ahead = entry
                    .branch
                    .as_deref()
                    .map(|b| git_plan.commit_count_ahead(b))
                    .unwrap_or(0);
                ManagedAgentSummary {
                    name: entry.name.clone(),
                    role: entry.role.clone(),
                    command: entry.command.clone(),
                    readonly: entry.readonly,
                    branch: entry.branch.clone(),
                    commits_ahead,
                    max_iterations: entry.max_iterations,
                    current_iteration: entry.current_iteration,
                    last_summary: entry.last_summary.clone(),
                    last_next_steps: entry.last_next_steps.clone(),
                    state: entry.state.clone(),
                }
            })
            .collect()
    }

    fn running_names(&self) -> Vec<String> {
        self.order
            .iter()
            .filter_map(|name| self.agents.get(name))
            .filter(|e| matches!(e.state, ManagedAgentState::Running))
            .map(|e| e.name.clone())
            .collect()
    }

    fn all_agent_names_with_coordinator(&self, coordinator_name: &str, exclude: &str) -> Vec<String> {
        let mut names = vec![coordinator_name.to_string()];
        for n in &self.order {
            if n != exclude && n != coordinator_name {
                names.push(n.clone());
            }
        }
        names
    }
}

fn reap_finished_handles(
    shared: &(Mutex<SupervisorState>, Condvar),
    handles: &mut BTreeMap<String, ScopedJoinHandle<'_, ()>>,
) {
    let finished: Vec<String> = {
        let guard = shared.0.lock().unwrap_or_else(|p| p.into_inner());
        handles
            .keys()
            .filter(|name| {
                guard
                    .agents
                    .get(*name)
                    .is_some_and(|e| !matches!(e.state, ManagedAgentState::Running))
            })
            .cloned()
            .collect()
    };
    for name in finished {
        if let Some(h) = handles.remove(&name) {
            let _ = h.join();
        }
    }
}

fn stop_all_remaining_workers(
    shared: &(Mutex<SupervisorState>, Condvar),
    handles: &mut BTreeMap<String, ScopedJoinHandle<'_, ()>>,
    reason: &str,
) {
    let tokens: Vec<Arc<CancelToken>> = {
        let mut guard = shared.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        for entry in guard.agents.values_mut() {
            if matches!(entry.state, ManagedAgentState::Running) {
                if entry.stop_reason.is_none() {
                    entry.stop_reason = Some(reason.to_string());
                }
                out.push(Arc::clone(&entry.cancel_token));
            }
        }
        out
    };
    for tok in tokens {
        tok.cancel();
    }
    let remaining: Vec<(String, ScopedJoinHandle<'_, ()>)> =
        std::mem::take(handles).into_iter().collect();
    for (_name, handle) in remaining {
        let _ = handle.join();
    }
}

/// Runs a coordinator-managed swarm where the coordinator agent manages worker agent lifetimes
/// (starting and stopping workers across turns) while [`SwarmLimitEnforcer`] independently and
/// programmatically enforces all project-file limits.
#[allow(clippy::too_many_arguments)]
pub fn run_coordinated_swarm_with_log<F>(
    config: &Config,
    opts: &CoordinatedSwarmOptions,
    ctx: &HostContext,
    git_guard: &mut SwarmGitGuard,
    inspector: &(dyn WorktreeInspector + Sync),
    log: &mut (dyn Write + Send),
    runner: F,
) -> Result<CoordinatedSwarmResult>
where
    F: Fn(&str, &Invocation, Option<&CancelToken>, &mut dyn FnMut(&str)) -> Result<RunOutput>
        + Sync,
{
    let tracker = TokenUsageTracker::new();
    run_coordinated_swarm_with_log_and_tracker(
        config,
        opts,
        ctx,
        git_guard,
        inspector,
        log,
        &tracker,
        runner,
    )
}

/// Like [`run_coordinated_swarm_with_log`], recording every coordinator and worker invocation's
/// token usage into `usage_tracker` so callers still have a complete report even on error.
#[allow(clippy::too_many_arguments)]
pub fn run_coordinated_swarm_with_log_and_tracker<F>(
    config: &Config,
    opts: &CoordinatedSwarmOptions,
    ctx: &HostContext,
    git_guard: &mut SwarmGitGuard,
    inspector: &(dyn WorktreeInspector + Sync),
    log: &mut (dyn Write + Send),
    usage_tracker: &TokenUsageTracker,
    runner: F,
) -> Result<CoordinatedSwarmResult>
where
    F: Fn(&str, &Invocation, Option<&CancelToken>, &mut dyn FnMut(&str)) -> Result<RunOutput>
        + Sync,
{
    validate_agent_command(&opts.spec.coordinator.command)?;
    validate_agent_name(&opts.spec.coordinator.name)?;
    if opts.spec.coordinator.max_iterations == 0 {
        bail!("coordinator max_iterations must be at least 1");
    }

    let coord_name = opts.spec.coordinator.name.clone();
    let coord_cmd = opts.spec.coordinator.command.clone();
    let coord_max_iters = opts.spec.coordinator.max_iterations;
    let log_prefix = format!("[ai swarm:{coord_name}]");

    let mut coord_ctx = ctx.clone();
    coord_ctx.cwd = git_guard.plan().readonly_root.clone();
    coord_ctx.is_tty = false;
    let coord_overrides = effective_coordinator_overrides(opts, git_guard.plan());

    let shared_log = Mutex::new(log);
    let shared_state = Arc::new((
        Mutex::new(SupervisorState {
            enforcer: SwarmLimitEnforcer::new(&opts.spec),
            order: Vec::new(),
            agents: BTreeMap::new(),
            event_seq: 0,
            terminal_seq: 0,
        }),
        Condvar::new(),
    ));

    let write_coord_log = |msg: &str| {
        let mut guard = shared_log.lock().unwrap_or_else(|p| p.into_inner());
        let _ = writeln!(guard, "{msg}");
        let _ = guard.flush();
    };

    write_coord_log(&format!(
        "{log_prefix} Starting coordinator (max_iterations: {coord_max_iters})"
    ));
    write_coord_log(&format!(
        "{log_prefix}   enforced limits: {}",
        format_swarm_limits_summary(&opts.spec)
    ));

    let mut limit_rejections: Vec<String> = Vec::new();
    let mut previous_summary: Option<String> = None;
    let mut previous_next_steps: Option<String> = None;
    let mut previous_action_feedback: Vec<String> = Vec::new();
    let mut orchestrator_note: Option<String> = None;

    std::thread::scope(|scope| {
        let mut handles: BTreeMap<String, ScopedJoinHandle<'_, ()>> = BTreeMap::new();

        for iteration in 1..=coord_max_iters {
            reap_finished_handles(&shared_state, &mut handles);

            let (limits_snapshot, agents_snapshot, seq_before_turn, terminal_before_turn) = {
                let guard = shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                (
                    guard.enforcer.usage_snapshot(),
                    guard.snapshot_agents(git_guard.plan()),
                    guard.event_seq,
                    guard.terminal_seq,
                )
            };

            let iter_prompt = build_coordinator_prompt(&CoordinatorPromptContext {
                coordinator_name: &coord_name,
                coordinator_extra_prompt: opts.spec.coordinator.prompt.as_deref(),
                project_goal: opts.spec.project_goal.as_deref(),
                base_commit_short: &git_guard.plan().repo.base_head_short,
                target_branch: git_guard.plan().target_branch.as_deref(),
                mcp_servers: &opts.base_overrides.mcp_servers,
                limits: &limits_snapshot,
                agents: &agents_snapshot,
                iteration,
                max_iterations: coord_max_iters,
                previous_summary: previous_summary.as_deref(),
                previous_next_steps: previous_next_steps.as_deref(),
                action_feedback: &previous_action_feedback,
                orchestrator_note: orchestrator_note.as_deref(),
            });

            let cmd_args = match build_agent_command_args_with_model(
                &coord_cmd,
                opts.spec.coordinator.model.as_deref(),
                &iter_prompt,
            ) {
                Ok(a) => a,
                Err(e) => {
                    stop_all_remaining_workers(&shared_state, &mut handles, "coordinator error");
                    return Err(e);
                }
            };
            let invocation = match build_invocation(
                config,
                &coord_cmd,
                &cmd_args,
                &coord_overrides,
                &coord_ctx,
            ) {
                Ok(inv) => inv,
                Err(e) => {
                    stop_all_remaining_workers(&shared_state, &mut handles, "coordinator error");
                    return Err(e);
                }
            };

            write_coord_log(&format!(
                "\n{log_prefix} === Coordinator Turn {iteration}/{coord_max_iters} (active workers: {}/{}, total started: {}) ===",
                limits_snapshot.active_total,
                limits_snapshot.max_concurrent_agents,
                limits_snapshot.total_started
            ));

            let started_at = Instant::now();
            let mut parser = AgyStreamParser::new();
            let mut status_filter = StatusBlockLineFilter::new(
                COORDINATOR_STATUS_OPEN_TAG,
                COORDINATOR_STATUS_CLOSE_TAG,
            );
            let run_out_res = {
                let mut on_line = |line: &str| {
                    parser.push_line_events(line, |event| match event {
                        AgentStreamLine::Text(text_line) => {
                            if let Some(visible) = status_filter.filter_line(text_line) {
                                let mut guard =
                                    shared_log.lock().unwrap_or_else(|p| p.into_inner());
                                let _ =
                                    writeln!(guard, "{log_prefix}   [turn {iteration}] {visible}");
                                let _ = guard.flush();
                            }
                        }
                        AgentStreamLine::Activity(activity) => {
                            let mut guard = shared_log.lock().unwrap_or_else(|p| p.into_inner());
                            let _ = writeln!(guard, "{log_prefix}   [turn {iteration}] {activity}");
                            let _ = guard.flush();
                        }
                    });
                };
                runner(&coord_name, &invocation, None, &mut on_line)
            };
            let elapsed_secs = started_at.elapsed().as_secs_f64();
            let run_out = match run_out_res {
                Ok(o) => o,
                Err(e) => {
                    usage_tracker.record(
                        &coord_name,
                        "coordinator",
                        &coord_cmd,
                        iteration,
                        InvocationOutcomeStatus::Failed,
                        elapsed_secs,
                        None,
                        None,
                    );
                    stop_all_remaining_workers(&shared_state, &mut handles, "coordinator error");
                    return Err(e);
                }
            };

            if !run_out.success {
                let agy_out = parser.finish(&run_out.stdout, |_| {});
                if let Some(usage) = agy_out.usage {
                    write_coord_log(&format!("{log_prefix}   tokens: {usage}"));
                }
                usage_tracker.record(
                    &coord_name,
                    "coordinator",
                    &coord_cmd,
                    iteration,
                    InvocationOutcomeStatus::Failed,
                    elapsed_secs,
                    agy_out.conversation_id,
                    agy_out.usage,
                );
                let code_desc = match run_out.exit_code {
                    Some(code) => format!("exit code {code}"),
                    None => "terminated by signal".to_string(),
                };
                write_coord_log(&format!(
                    "{log_prefix}   status: failed ({code_desc}) after {elapsed_secs:.1}s"
                ));
                stop_all_remaining_workers(&shared_state, &mut handles, "coordinator failed");
                let err_source = agy_out
                    .error
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!agy_out.text.trim().is_empty()).then_some(agy_out.text.as_str()))
                    .unwrap_or(run_out.stdout.as_str());
                let snippet = truncate_utf8(err_source.trim(), 512);
                if snippet.is_empty() {
                    bail!(
                        "coordinator '{}' ('{}') failed on turn {} ({})",
                        coord_name,
                        coord_cmd,
                        iteration,
                        code_desc
                    );
                } else {
                    bail!(
                        "coordinator '{}' ('{}') failed on turn {} ({}):\n{}",
                        coord_name,
                        coord_cmd,
                        iteration,
                        code_desc,
                        snippet
                    );
                }
            }

            let agy_out = parser.finish(&run_out.stdout, |text_line| {
                if let Some(visible) = status_filter.filter_line(text_line) {
                    let mut guard = shared_log.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = writeln!(guard, "{log_prefix}   [turn {iteration}] {visible}");
                    let _ = guard.flush();
                }
            });
            usage_tracker.record(
                &coord_name,
                "coordinator",
                &coord_cmd,
                iteration,
                InvocationOutcomeStatus::Success,
                elapsed_secs,
                agy_out.conversation_id.clone(),
                agy_out.usage,
            );

            write_coord_log(&format!("{log_prefix}   duration: {elapsed_secs:.1}s"));
            if let Some(usage) = agy_out.usage {
                write_coord_log(&format!("{log_prefix}   tokens: {usage}"));
            }

            let status = match parse_coordinator_status_detailed(&agy_out.text) {
                CoordinatorStatusParse::Found(s) => s,
                CoordinatorStatusParse::Missing => {
                    write_coord_log(&format!(
                        "{log_prefix}   status: continuing (no <ai_coordinator_status> block found; reminding coordinator)"
                    ));
                    previous_summary = non_empty_multiline(&truncate_utf8(
                        agy_out.text.trim(),
                        MAX_COORDINATOR_SECTION_BYTES,
                    ));
                    previous_next_steps = None;
                    previous_action_feedback.clear();
                    orchestrator_note = Some(
                        "Your previous response did not end with a valid <ai_coordinator_status> block. End your response with <ai_coordinator_status>...</ai_coordinator_status>."
                            .to_string(),
                    );
                    continue;
                }
                CoordinatorStatusParse::Invalid(reason) => {
                    write_coord_log(&format!(
                        "{log_prefix}   status: continuing (invalid status block: {reason})"
                    ));
                    previous_summary = non_empty_multiline(&truncate_utf8(
                        agy_out.text.trim(),
                        MAX_COORDINATOR_SECTION_BYTES,
                    ));
                    previous_next_steps = None;
                    previous_action_feedback.clear();
                    orchestrator_note = Some(format!(
                        "Your previous <ai_coordinator_status> block could not be parsed: {reason}. Fix the formatting and try again."
                    ));
                    continue;
                }
            };

            {
                let mut guard = shared_log.lock().unwrap_or_else(|p| p.into_inner());
                log_multiline_field_with_prefix(
                    &mut *guard,
                    &log_prefix,
                    "coordinator summary",
                    &status.summary,
                );
                let _ = guard.flush();
            }

            // Execute requested actions in order, programmatically enforcing project limits
            // independent of the coordinator.
            let mut turn_feedback = Vec::new();
            let mut started_or_stopped_any = false;
            let mut stop_terminations: u64 = 0;

            for action in &status.actions {
                reap_finished_handles(&shared_state, &mut handles);
                match action {
                    CoordinatorAction::Stop { agent, reason } => {
                        let target_token = {
                            let mut guard =
                                shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                            match guard.agents.get_mut(agent) {
                                Some(entry) if matches!(entry.state, ManagedAgentState::Running) => {
                                    entry.stop_reason = reason.clone();
                                    Some(Arc::clone(&entry.cancel_token))
                                }
                                Some(entry) => {
                                    let msg = format!(
                                        "IGNORED stop({agent}): agent is not running (state: {:?})",
                                        state_label(&entry.state)
                                    );
                                    write_coord_log(&format!("{log_prefix}   {msg}"));
                                    turn_feedback.push(msg);
                                    None
                                }
                                None => {
                                    let msg = format!(
                                        "IGNORED stop({agent}): unknown agent name '{agent}'"
                                    );
                                    write_coord_log(&format!("{log_prefix}   {msg}"));
                                    turn_feedback.push(msg);
                                    None
                                }
                            }
                        };

                        if let Some(tok) = target_token {
                            started_or_stopped_any = true;
                            stop_terminations += 1;
                            tok.cancel();
                            if let Some(handle) = handles.remove(agent) {
                                let _ = handle.join();
                            }
                            let msg = match reason {
                                Some(r) => format!("OK stop({agent}): stopped (reason: {r})"),
                                None => format!("OK stop({agent}): stopped"),
                            };
                            write_coord_log(&format!("{log_prefix}   {msg}"));
                            turn_feedback.push(msg);
                        }
                    }
                    CoordinatorAction::Start(req) => {
                        let reservation = {
                            let mut guard =
                                shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                            guard.enforcer.try_reserve_start(req)
                        };

                        let approved = match reservation {
                            Ok(app) => app,
                            Err(violation) => {
                                let msg = format!(
                                    "REJECTED start(role={}): {}",
                                    req.role, violation
                                );
                                write_coord_log(&format!(
                                    "{log_prefix}   [limit enforced] {msg}"
                                ));
                                limit_rejections.push(msg.clone());
                                turn_feedback.push(msg);
                                continue;
                            }
                        };

                        let ws = match git_guard.add_workspace(&approved.name, approved.readonly) {
                            Ok(ws) => ws,
                            Err(err) => {
                                let mut guard =
                                    shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                                guard
                                    .enforcer
                                    .rollback_failed_launch(&approved.role, &approved.name);
                                let msg = format!(
                                    "FAILED start(role={}, name={}): failed to prepare workspace: {err}",
                                    approved.role, approved.name
                                );
                                write_coord_log(&format!("{log_prefix}   {msg}"));
                                turn_feedback.push(msg);
                                continue;
                            }
                        };

                        let cancel_token = Arc::new(CancelToken::new());
                        let teammates = {
                            let mut guard =
                                shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                            guard.order.push(approved.name.clone());
                            guard.agents.insert(
                                approved.name.clone(),
                                ManagedAgentEntry {
                                    name: approved.name.clone(),
                                    role: approved.role.clone(),
                                    command: approved.command.clone(),
                                    readonly: approved.readonly,
                                    branch: ws.branch.clone(),
                                    max_iterations: approved.max_iterations,
                                    current_iteration: 0,
                                    last_summary: None,
                                    last_next_steps: None,
                                    stop_reason: None,
                                    state: ManagedAgentState::Running,
                                    cancel_token: Arc::clone(&cancel_token),
                                },
                            );
                            guard.all_agent_names_with_coordinator(&coord_name, &approved.name)
                        };

                        let mut worker_overrides = opts.base_overrides.clone();
                        if approved.readonly {
                            worker_overrides.workdir_access = Some(WorkdirAccess::ReadOnly);
                        }
                        worker_overrides
                            .extra_mounts
                            .extend(git_guard.plan().extra_mounts_for(&approved.name));
                        let mut worker_ctx = ctx.clone();
                        worker_ctx.cwd = ws.workdir.clone();
                        let git_coord = git_guard.plan().git_context_for(&approved.name);

                        let worker_opts = AgentOptions {
                            command: approved.command.clone(),
                            model: approved.model.clone(),
                            name: approved.name.clone(),
                            comms_socket_dir: Some(opts.comms_socket_dir.clone()),
                            teammates,
                            git_coord: Some(git_coord),
                            prompt: approved.prompt.clone(),
                            max_iterations: approved.max_iterations,
                            overrides: worker_overrides,
                        };

                        let branch_info = match &ws.branch {
                            Some(b) => format!("branch '{b}'"),
                            None => "read-only".to_string(),
                        };
                        let msg = format!(
                            "OK start(role={}) -> '{}' ({}, max_iterations={})",
                            approved.role, approved.name, branch_info, approved.max_iterations
                        );
                        write_coord_log(&format!("{log_prefix}   {msg}"));
                        turn_feedback.push(msg);
                        started_or_stopped_any = true;

                        let worker_name = approved.name.clone();
                        let worker_role = approved.role.clone();
                        let shared_state_clone = Arc::clone(&shared_state);
                        let shared_log_ref = &shared_log;
                        let runner_ref = &runner;

                        let handle = scope.spawn(move || {
                            let mut writer = SyncPrefixedWriter::new(shared_log_ref);
                            let mut on_iter = |iter_num: usize,
                                               iter_status: Option<&crate::swarm::IterationStatus>| {
                                let mut guard = shared_state_clone
                                    .0
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                if let Some(entry) = guard.agents.get_mut(&worker_name) {
                                    entry.current_iteration = iter_num;
                                    if let Some(st) = iter_status {
                                        if !st.summary.trim().is_empty() {
                                            entry.last_summary = Some(st.summary.clone());
                                        }
                                        entry.last_next_steps = st.next_steps.clone();
                                    }
                                }
                                guard.event_seq += 1;
                                shared_state_clone.1.notify_all();
                            };

                            let run_res = run_agent_loop_managed_with_log_and_tracker(
                                config,
                                &worker_opts,
                                &worker_ctx,
                                inspector,
                                &mut writer,
                                Some(&cancel_token),
                                Some((usage_tracker, worker_role.as_str())),
                                &mut on_iter,
                                |inv, tok, on_line| runner_ref(&worker_name, inv, tok, on_line),
                            );
                            let _ = writer.flush();

                            let mut guard = shared_state_clone
                                .0
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            guard.enforcer.release_active(&worker_role);
                            if let Some(entry) = guard.agents.get_mut(&worker_name) {
                                match run_res {
                                    Ok(AgentLoopOutcome::Completed(res)) => {
                                        entry.current_iteration = res.iterations_run;
                                        if !res.summary.trim().is_empty() {
                                            entry.last_summary = Some(res.summary.clone());
                                        }
                                        entry.last_next_steps = None;
                                        entry.state = ManagedAgentState::Completed {
                                            iterations_run: res.iterations_run,
                                            summary: res.summary,
                                            commit_message: res.commit_message,
                                        };
                                    }
                                    Ok(AgentLoopOutcome::Stopped {
                                        iterations_run,
                                        summary,
                                        ..
                                    }) => {
                                        entry.current_iteration = iterations_run;
                                        if !summary.trim().is_empty() {
                                            entry.last_summary = Some(summary.clone());
                                        }
                                        let reason = entry.stop_reason.clone();
                                        entry.state = ManagedAgentState::Stopped {
                                            iterations_run,
                                            summary,
                                            reason,
                                        };
                                    }
                                    Err(err) => {
                                        let iters = entry.current_iteration;
                                        entry.state = ManagedAgentState::Failed {
                                            iterations_run: iters,
                                            error: err.to_string(),
                                        };
                                    }
                                }
                            }
                            guard.event_seq += 1;
                            guard.terminal_seq += 1;
                            shared_state_clone.1.notify_all();
                        });

                        handles.insert(approved.name, handle);
                    }
                }
            }

            reap_finished_handles(&shared_state, &mut handles);

            if status.done {
                let still_running = {
                    let guard = shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                    guard.running_names()
                };
                if still_running.is_empty() {
                    write_coord_log(&format!("{log_prefix}   status: swarm complete"));
                    let agents = {
                        let guard = shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                        guard.snapshot_agents(git_guard.plan())
                    };
                    return Ok(CoordinatedSwarmResult {
                        coordinator_name: coord_name,
                        coordinator_iterations: iteration,
                        coordinator_summary: status.summary,
                        agents,
                        limit_rejections,
                        token_report: usage_tracker.build_report(),
                    });
                }

                let note = format!(
                    "You set <done>true</done>, but worker agent(s) [{}] are still running. Either wait for them to complete or explicitly stop them in <actions> before marking the swarm done.",
                    still_running.join(", ")
                );
                write_coord_log(&format!(
                    "{log_prefix}   status: incomplete ({})",
                    single_line_preview(&note, 200)
                ));
                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = status.next_steps;
                previous_action_feedback = turn_feedback;
                orchestrator_note = Some(note);
                continue;
            }

            // Decide whether to wait for running workers before the next coordinator turn.
            let wait_mode = status.wait.unwrap_or(CoordinatorWaitMode::Any);
            let effective_wait = match wait_mode {
                CoordinatorWaitMode::None if !started_or_stopped_any => CoordinatorWaitMode::Any,
                other => other,
            };

            let has_running = {
                let guard = shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                guard.enforcer.active_total() > 0
            };

            if has_running && effective_wait != CoordinatorWaitMode::None {
                let wait_label = match effective_wait {
                    CoordinatorWaitMode::Any => "any worker completion",
                    CoordinatorWaitMode::All => "all workers to finish",
                    CoordinatorWaitMode::Step => "next worker iteration",
                    CoordinatorWaitMode::None => unreachable!(),
                };
                write_coord_log(&format!("{log_prefix}   waiting for {wait_label}..."));

                let terminal_target = terminal_before_turn + stop_terminations;
                let event_target = seq_before_turn + stop_terminations;
                let mut guard = shared_state.0.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    let active = guard.enforcer.active_total();
                    if active == 0 {
                        break;
                    }
                    match effective_wait {
                        CoordinatorWaitMode::Any => {
                            if guard.terminal_seq > terminal_target {
                                break;
                            }
                        }
                        CoordinatorWaitMode::Step => {
                            if guard.event_seq > event_target {
                                break;
                            }
                        }
                        CoordinatorWaitMode::All => {}
                        CoordinatorWaitMode::None => break,
                    }
                    guard = shared_state
                        .1
                        .wait(guard)
                        .unwrap_or_else(|p| p.into_inner());
                }
                drop(guard);
                reap_finished_handles(&shared_state, &mut handles);
            }

            previous_summary = non_empty_multiline(&status.summary);
            previous_next_steps = status.next_steps;
            previous_action_feedback = turn_feedback;
            orchestrator_note = None;
        }

        // Coordinator exhausted its max_iterations without completing; stop any lingering workers.
        stop_all_remaining_workers(
            &shared_state,
            &mut handles,
            "coordinator reached max iterations",
        );
        let last_detail = previous_next_steps
            .or(previous_summary)
            .unwrap_or_else(|| "no status summary reported".to_string());
        write_coord_log(&format!(
            "\n{log_prefix} Stopped: coordinator reached max iterations ({coord_max_iters}) without completion."
        ));
        bail!(
            "coordinator '{}' did not complete the swarm within {} iterations (last status: {})",
            coord_name,
            coord_max_iters,
            last_detail
        )
    })
}

fn state_label(state: &ManagedAgentState) -> &'static str {
    match state {
        ManagedAgentState::Running => "running",
        ManagedAgentState::Completed { .. } => "completed",
        ManagedAgentState::Stopped { .. } => "stopped",
        ManagedAgentState::Failed { .. } => "failed",
    }
}
