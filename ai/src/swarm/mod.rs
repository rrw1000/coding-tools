pub mod coordinator;
pub mod git;

use crate::swarm::git::{
    conflicted_files, is_git_ancestor, is_merge_in_progress, MergeConflictContext,
    MergeResolutionResult, SwarmGitContext, SwarmGitPlan, WorktreeInspector, WorktreeSnapshot,
};
use crate::isolate::config::{Config, ToolName, WorkdirAccess};
use crate::isolate::runner::{
    build_invocation, CancelToken, ExtraMount, HostContext, Invocation, InvocationOverrides,
    RunOutput, COMMS_SOCKET_CONTAINER_PATH,
};
use crate::mcp::{render_mcp_prompt_section, McpServerPromptInfo};
use crate::project::ResolvedAgentInstance;
use crate::usage::{
    AgentStreamLine, AgyStreamParser, InvocationOutcomeStatus, TokenUsage, TokenUsageTracker,
};
use anyhow::{bail, Result};
use serde::Deserialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// Default maximum number of autonomous iterations before stopping.
pub const DEFAULT_MAX_ITERATIONS: usize = 10;

const MAX_CONTEXT_SECTION_BYTES: usize = 4096;
const STATUS_OPEN_TAG: &str = "<ai_agent_status>";
const STATUS_CLOSE_TAG: &str = "</ai_agent_status>";

/// Validates that `cmd_name` is supported by `ai agent`, `ai swarm`, and `ai review`.
///
/// Currently `agy` and `pi` are supported; `bash` and other commands are rejected explicitly.
pub fn validate_agent_command(cmd_name: &str) -> Result<()> {
    match ToolName::from_command(cmd_name) {
        ToolName::Agy | ToolName::Pi => Ok(()),
        ToolName::Other if cmd_name == "bash" => bail!(
            "command 'bash' is not supported by 'ai agent', 'ai swarm', or 'ai review' (supported: 'agy', 'pi')"
        ),
        ToolName::Other => bail!(
            "unsupported agent command '{}': supported commands are 'agy' and 'pi'",
            cmd_name
        ),
    }
}

/// Validates that an agent name is safe for use in comms identities and git branch names.
pub fn validate_agent_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("agent NAME cannot be empty");
    }
    if trimmed != name
        || trimmed == "."
        || trimmed == ".."
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        bail!(
            "invalid agent NAME '{}': must contain only ASCII letters, digits, '-', '_', or '.' (and cannot be '.' or '..')",
            name
        );
    }
    Ok(())
}

/// Validates agent options before launching any container.
pub fn validate_agent_options(opts: &AgentOptions) -> Result<()> {
    validate_agent_command(&opts.command)?;
    validate_agent_name(&opts.name)?;
    if let Some(dir) = &opts.comms_socket_dir {
        if dir.as_os_str().is_empty() {
            bail!("comms_socket_dir cannot be empty");
        }
    }
    if opts.prompt.trim().is_empty() {
        bail!("PROMPT cannot be empty");
    }
    if opts.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    Ok(())
}

/// Renders the shared prompt section telling an agent its name, its teammates, and how to
/// communicate via the containerized communication server (`comms` CLI / Unix socket).
pub fn render_comms_prompt_section(agent_name: &str, teammates: &[String]) -> String {
    let mut out = format!(
        "## Agent Identity & Inter-Agent Communication\n\
         - Your agent name is `{agent_name}`.\n"
    );
    if !teammates.is_empty() {
        out.push_str(&format!(
            "- Teammates running alongside you: {}.\n",
            teammates.join(", ")
        ));
    }
    out.push_str(&format!(
        "- Inter-agent communication is handled by a dedicated communication server reachable via the `comms` CLI (connected over `{COMMS_SOCKET_CONTAINER_PATH}` with `ISOLATE_AGENT_NAME={agent_name}`).\n\
         - Do NOT attempt to write directly to a `/comms` filesystem directory; all messages sent through `comms` are automatically logged progressively by the server into `comms.json` in the host comms directory.\n\
         - Use `comms` to announce your existence, coordinate work, and talk to other agents:\n\
           - `comms announce \"<status>\"` — announce yourself and what you are working on\n\
           - `comms send [--to <agent>] [--reply-to <id>] \"<message>\"` — send a message to all agents or a specific teammate\n\
           - `comms list [--since <id>] [--from <agent>] [--to <agent>]` — read logged messages from other agents\n\
           - `comms who` — list agents that have checked in\n\n"
    ));
    out
}

/// Renders the shared prompt section explaining the captive Chromium, Playwright, Android
/// emulator, and visual/UI verification tools pre-installed inside the `isolate` container.
pub fn render_visual_verification_prompt_section() -> &'static str {
    "## Visual Web & Android Verification Tools\n\
     When modifying or reviewing a web or Android application, you can verify rendered UI and runtime behavior inside this container (loopback `127.0.0.1`/`localhost` is allowed):\n\
     - **Web apps**: Captive Chromium (`chromium` / `google-chrome`, `CHROME_BIN=/usr/local/bin/chromium`) and Playwright (`playwright`, `@playwright/test`, `NODE_PATH=/usr/local/lib/node_modules`, `PLAYWRIGHT_BROWSERS_PATH=/usr/local/share/ms-playwright`) are pre-installed and configured to run headless without extra sandbox flags.\n\
       - `webcheck capture --serve-dir ./dist / --viewport 1280x800 --viewport 390x844 --out /tmp/preview.png --fail-on-error`\n\
       - `webcheck capture --serve \"npm run dev -- --host 127.0.0.1 --port 4173\" http://127.0.0.1:4173 --out /tmp/app.png --fail-on-error`\n\
       - `webcheck diff /tmp/before.png /tmp/after.png --out /tmp/diff.png` (uses ImageMagick `compare` / `identify`)\n\
     - **Android apps**: OpenJDK 17, Android SDK (`ANDROID_HOME=/usr/local/android-sdk`, API 35 platform & build-tools, `adb`, `emulator`), and a pre-baked Pixel AVD (`isolate_pixel`) are pre-installed and managed via `android-emu` (uses `/dev/kvm` automatically when available, with software fallback otherwise):\n\
       - `android-emu start` (boots headless emulator and disables animations) and `android-emu stop` when finished\n\
       - `android-emu install <app.apk> --launch <package-or-pkg/activity>`\n\
       - `android-emu screenshot --out /tmp/android.png` and `android-emu ui-dump` (UI hierarchy XML)\n\
       - `android-emu tap <x> <y>`, `android-emu text <str>`, `android-emu key <keycode>`, `android-emu swipe <x1> <y1> <x2> <y2>`\n\
       - `android-emu logcat --package <pkg> --lines 200` (inspect app logs/crashes) or `./gradlew connectedDebugAndroidTest`\n\
     - Visually inspect captured PNG screenshots directly using your file/image viewing tool, and save temporary screenshots under `/tmp` so they do not pollute the repository working tree.\n\n"
}

/// Renders the git coordination prompt section for agents participating in an `ai swarm`.
pub fn render_git_coordination_prompt_section(gc: &SwarmGitContext) -> String {
    let mut out = String::from("## Git Coordination\n");
    if let Some(branch) = &gc.branch {
        out.push_str(&format!(
            "- You are working in an isolated git worktree checked out on branch `{branch}` (branched from `{}`).\n\
             - All agents in this swarm share the same git object store (`.git`), so commits you make on `{branch}` are immediately visible to teammates.\n",
            gc.base_commit_short
        ));
    } else {
        out.push_str(&format!(
            "- You are running in read-only mode on the shared git repository (base commit `{}`).\n",
            gc.base_commit_short
        ));
    }

    if !gc.teammate_branches.is_empty() {
        let formatted: Vec<String> = gc
            .teammate_branches
            .iter()
            .map(|(name, br)| format!("`{name}` -> `{br}`"))
            .collect();
        out.push_str(&format!(
            "- Writable teammate branches: {}.\n",
            formatted.join(", ")
        ));
    }

    if let Some(branch) = &gc.branch {
        out.push_str(&format!(
            "- Commit logical, verified units of work directly onto `{branch}` (`git add ... && git commit -m \"...\"`).\n\
             - Do NOT run `git push`, rewrite other agents' branches, or switch away from `{branch}`.\n\
             - To inspect or integrate teammate work, use `git log {base}..<branch>`, `git diff {base}..<branch>`, `git cherry-pick <sha>`, or `git merge <branch>`.\n",
            base = gc.base_commit_short
        ));
        if let Some(target) = &gc.target_branch {
            out.push_str(&format!(
                "- The project specification for this swarm run is recorded at `.swarm/swarm.yaml`; do NOT modify or delete `.swarm/swarm.yaml`.\n\
                 - When the swarm finishes, completed branches will be merged into `{target}` automatically; keep committing directly onto `{branch}`.\n"
            ));
        }
        out.push_str(
            "- Coordinate commits, branch updates, and merge/review handoffs with teammates via `comms`.\n\n",
        );
    } else {
        out.push_str(&format!(
            "- Inspect teammate commits and diffs using `git log {base}..<branch>`, `git diff {base}..<branch>`, and `git show <sha>`.\n",
            base = gc.base_commit_short
        ));
        if let Some(target) = &gc.target_branch {
            out.push_str(&format!(
                "- When the swarm finishes, completed teammate branches will be merged into `{target}`.\n"
            ));
        }
        out.push_str("- Share review findings and concrete commit/file feedback via `comms`.\n\n");
    }

    out
}

/// Builds the command-specific non-interactive CLI arguments for an agent iteration.
///
/// - For `agy`, uses `--dangerously-skip-permissions --output-format stream-json --print <prompt>`.
/// - For `pi`, uses `--mode json --no-session --print <prompt>`.
pub fn build_agent_command_args(cmd_name: &str, prompt: &str) -> Result<Vec<String>> {
    build_agent_command_args_with_model(cmd_name, None, prompt)
}

/// Like [`build_agent_command_args`], prepending `--model <MODEL>` when `model` is set.
pub fn build_agent_command_args_with_model(
    cmd_name: &str,
    model: Option<&str>,
    prompt: &str,
) -> Result<Vec<String>> {
    validate_agent_command(cmd_name)?;
    let normalized_model = crate::project::normalize_optional_model(model)?;
    let mut args = Vec::new();
    if let Some(m) = normalized_model {
        args.push("--model".to_string());
        args.push(m);
    }
    match ToolName::from_command(cmd_name) {
        ToolName::Agy => {
            args.extend([
                "--dangerously-skip-permissions".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--print".to_string(),
                prompt.to_string(),
            ]);
            Ok(args)
        }
        ToolName::Pi => {
            args.extend([
                "--mode".to_string(),
                "json".to_string(),
                "--no-session".to_string(),
                "--print".to_string(),
                prompt.to_string(),
            ]);
            Ok(args)
        }
        ToolName::Other => bail!(
            "unsupported agent command '{}': supported commands are 'agy' and 'pi'",
            cmd_name
        ),
    }
}

/// Configuration for an autonomous `ai agent` or `ai swarm` run.
#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub command: String,
    pub model: Option<String>,
    pub name: String,
    /// Optional host socket directory mounted at `/run/isolate-comms` for the comms server socket.
    /// When `None`, the agent runs standalone without inter-agent communication.
    pub comms_socket_dir: Option<PathBuf>,
    /// Optional peer agent names running concurrently in the same swarm.
    pub teammates: Vec<String>,
    /// Optional git branch/coordination context when running inside a git-coordinated `ai swarm`.
    pub git_coord: Option<SwarmGitContext>,
    pub prompt: String,
    pub max_iterations: usize,
    pub overrides: InvocationOverrides,
}

/// Returns `InvocationOverrides` wired to the comms server socket, `ISOLATE_AGENT_NAME`,
/// and git author/branch environment variables when applicable.
pub fn effective_agent_overrides(opts: &AgentOptions) -> InvocationOverrides {
    let mut effective = opts.overrides.clone();
    if let Some(sock_dir) = &opts.comms_socket_dir {
        effective.comms_socket_dir = Some(sock_dir.clone());
        effective.extra_env.insert(
            "ISOLATE_COMMS_SOCKET".to_string(),
            COMMS_SOCKET_CONTAINER_PATH.to_string(),
        );
        effective
            .extra_env
            .insert("ISOLATE_AGENT_NAME".to_string(), opts.name.clone());
    }
    if let Some(gc) = &opts.git_coord {
        effective
            .extra_env
            .insert("ISOLATE_SWARM_BASE".to_string(), gc.base_commit.clone());
        if let Some(target) = &gc.target_branch {
            effective
                .extra_env
                .insert("ISOLATE_SWARM_TARGET_BRANCH".to_string(), target.clone());
        }
        if let Some(branch) = &gc.branch {
            effective
                .extra_env
                .insert("ISOLATE_SWARM_BRANCH".to_string(), branch.clone());
            let email = format!("{}@swarm.local", opts.name);
            effective
                .extra_env
                .insert("GIT_AUTHOR_NAME".to_string(), opts.name.clone());
            effective
                .extra_env
                .insert("GIT_AUTHOR_EMAIL".to_string(), email.clone());
            effective
                .extra_env
                .insert("GIT_COMMITTER_NAME".to_string(), opts.name.clone());
            effective
                .extra_env
                .insert("GIT_COMMITTER_EMAIL".to_string(), email);
        }
    }
    effective
}

/// Outcome of a single agent instance inside a multi-agent composition run.
#[derive(Debug)]
pub struct ComposedAgentOutcome {
    pub instance: ResolvedAgentInstance,
    pub result: Result<AgentRunResult>,
}

/// Thread-safe `Write` adapter that serializes line-oriented writes from concurrent agents.
struct SyncPrefixedWriter<'a, 'b> {
    inner: &'a Mutex<&'b mut (dyn Write + Send)>,
    line_buf: Vec<u8>,
}

impl<'a, 'b> SyncPrefixedWriter<'a, 'b> {
    fn new(inner: &'a Mutex<&'b mut (dyn Write + Send)>) -> Self {
        Self {
            inner,
            line_buf: Vec::new(),
        }
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if self.line_buf.is_empty() {
            return Ok(());
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.write_all(&self.line_buf)?;
        guard.flush()?;
        self.line_buf.clear();
        Ok(())
    }
}

impl Write for SyncPrefixedWriter<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.line_buf.extend_from_slice(buf);
        if self.line_buf.contains(&b'\n') {
            self.flush_buffer()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()
    }
}

/// Runs all expanded agent instances concurrently against the shared communication server
/// (and optional per-agent git worktree/branch coordination plan).
#[allow(clippy::too_many_arguments)]
pub fn run_agent_composition_with_log<F>(
    config: &Config,
    instances: &[ResolvedAgentInstance],
    comms_socket_dir: &Path,
    git_plan: Option<&SwarmGitPlan>,
    base_overrides: &InvocationOverrides,
    ctx: &HostContext,
    inspector: &(dyn WorktreeInspector + Sync),
    log: &mut (dyn Write + Send),
    runner: F,
) -> Vec<ComposedAgentOutcome>
where
    F: Fn(&str, &Invocation, &mut dyn FnMut(&str)) -> Result<RunOutput> + Sync,
{
    let all_names: Vec<String> = instances.iter().map(|i| i.name.clone()).collect();
    let shared_log = Mutex::new(log);

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(instances.len());
        for inst in instances {
            let teammates: Vec<String> = all_names
                .iter()
                .filter(|n| **n != inst.name)
                .cloned()
                .collect();
            let mut overrides = base_overrides.clone();
            if inst.readonly {
                overrides.workdir_access = Some(WorkdirAccess::ReadOnly);
            }
            let mut agent_ctx = ctx.clone();
            let git_coord = if let Some(plan) = git_plan {
                if let Some(ws) = plan.workspace_for(&inst.name) {
                    agent_ctx.cwd = ws.workdir.clone();
                }
                overrides
                    .extra_mounts
                    .extend(plan.extra_mounts_for(&inst.name));
                Some(plan.git_context_for(&inst.name))
            } else {
                None
            };
            let opts = AgentOptions {
                command: inst.command.clone(),
                model: inst.model.clone(),
                name: inst.name.clone(),
                comms_socket_dir: Some(comms_socket_dir.to_path_buf()),
                teammates,
                git_coord,
                prompt: inst.prompt.clone(),
                max_iterations: inst.max_iterations,
                overrides,
            };
            let inst_clone = inst.clone();
            let shared_log_ref = &shared_log;
            let runner_ref = &runner;

            handles.push(scope.spawn(move || {
                let mut writer = SyncPrefixedWriter::new(shared_log_ref);
                let agent_name = inst_clone.name.clone();
                let res = run_agent_loop_with_log(
                    config,
                    &opts,
                    &agent_ctx,
                    inspector,
                    &mut writer,
                    |inv, on_line| runner_ref(&agent_name, inv, on_line),
                );
                let _ = writer.flush();
                ComposedAgentOutcome {
                    instance: inst_clone,
                    result: res,
                }
            }));
        }

        handles
            .into_iter()
            .map(|h| h.join().expect("agent worker thread panicked"))
            .collect()
    })
}

/// Structured status returned by the agent at the end of an iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IterationStatus {
    pub done: bool,
    pub summary: String,
    pub next_steps: Option<String>,
    pub commit_message: Option<String>,
}

/// Record of a single executed iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IterationRecord {
    pub iteration: usize,
    pub status: Option<IterationStatus>,
    pub raw_stdout: String,
    pub usage: Option<TokenUsage>,
    pub conversation_id: Option<String>,
}

/// Final outcome of a completed autonomous `ai swarm` agent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunResult {
    pub iterations_run: usize,
    pub summary: String,
    pub commit_message: String,
    pub initially_dirty: bool,
    pub head_moved: bool,
    pub final_worktree: WorktreeSnapshot,
    pub history: Vec<IterationRecord>,
    pub token_usage: TokenUsage,
}

/// Outcome of a cancellable autonomous agent loop managed by the swarm coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLoopOutcome {
    Completed(AgentRunResult),
    Stopped {
        iterations_run: usize,
        summary: String,
        token_usage: TokenUsage,
    },
}

/// Context used to render the prompt for a single iteration.
#[derive(Debug, Clone)]
pub struct IterationPromptContext<'a> {
    pub agent_name: &'a str,
    pub comms_enabled: bool,
    pub teammates: &'a [String],
    pub git_coord: Option<&'a SwarmGitContext>,
    pub mcp_servers: &'a [McpServerPromptInfo],
    pub user_prompt: &'a str,
    pub iteration: usize,
    pub max_iterations: usize,
    pub previous_summary: Option<&'a str>,
    pub previous_next_steps: Option<&'a str>,
    pub feedback_note: Option<&'a str>,
    pub worktree: &'a WorktreeSnapshot,
}

/// Renders the autonomous iteration prompt passed to the agent command.
pub fn build_iteration_prompt(pctx: &IterationPromptContext<'_>) -> String {
    let mut out = String::new();
    match pctx.git_coord {
        Some(gc) if gc.branch.is_some() => {
            out.push_str(
                "You are an autonomous coding agent participating in a git-coordinated swarm inside an isolated container.\n\
                 Your goal is to complete your assigned task in your dedicated git worktree/branch and coordinate with teammates via git and `comms`.\n\n",
            );
        }
        Some(_) => {
            out.push_str(
                "You are an autonomous read-only agent participating in a git-coordinated swarm inside an isolated container.\n\
                 Your goal is to inspect teammate branches via git, complete your review/analysis task, and share findings via `comms`.\n\n",
            );
        }
        None => {
            out.push_str(
                "You are an autonomous coding agent running inside an isolated container.\n\
                 Your goal is to complete the user's task in the current working directory and prepare a \
                 single, clean, cohesive change in the working tree with a git commit message ready for \
                 approval by the user.\n\n",
            );
        }
    }

    if pctx.comms_enabled {
        out.push_str(&render_comms_prompt_section(pctx.agent_name, pctx.teammates));
    }

    if let Some(gc) = pctx.git_coord {
        out.push_str(&render_git_coordination_prompt_section(gc));
    }

    if !pctx.mcp_servers.is_empty() {
        out.push_str(&render_mcp_prompt_section(pctx.mcp_servers));
    }

    out.push_str(render_visual_verification_prompt_section());

    out.push_str("## Task\n");
    out.push_str(pctx.user_prompt.trim());
    out.push_str("\n\n");

    out.push_str(&format!(
        "## Iteration\nIteration {} of {}.\n\n",
        pctx.iteration, pctx.max_iterations
    ));

    match pctx.git_coord {
        Some(gc) if gc.branch.is_some() => {
            let branch = gc.branch.as_deref().unwrap_or("");
            out.push_str(&format!(
                "## Rules\n\
                 1. Make all required edits in your isolated worktree on branch `{branch}`.\n\
                 2. Keep your commits clean and cohesive (remove temporary/debug files before finishing).\n\
                 3. Commit your completed work to `{branch}` (`git add ... && git commit -m \"...\"`); do NOT run `git push` or check out another agent's branch.\n\
                 4. Verify your work (build, tests, or careful inspection) as thoroughly as this environment allows before marking the task done.\n\
                 5. If more work is needed, set `<done>false</done>` and list concrete remaining steps in `<next_steps>` so the next iteration can continue seamlessly.\n\
                 6. Only when you believe your task is fully complete, set `<done>true</done>` and provide a concise summary commit message in `<commit_message>`.\n\n"
            ));
        }
        Some(_) => {
            out.push_str(
                "## Rules\n\
                 1. Your repository mount is read-only; do NOT attempt to edit files or create commits.\n\
                 2. Use `git log`, `git diff`, and `git show` to inspect teammate branches and commits.\n\
                 3. Share actionable feedback and status updates with teammates via `comms`.\n\
                 4. If more inspection is needed, set `<done>false</done>` and list concrete remaining steps in `<next_steps>`.\n\
                 5. When your role is complete, set `<done>true</done>` and provide a concise summary line in `<commit_message>`.\n\n",
            );
        }
        None => {
            out.push_str(
                "## Rules\n\
                 1. Make all required edits directly in the current working tree.\n\
                 2. Keep the result as a single clean, cohesive change (remove temporary/debug files before finishing).\n\
                 3. Do NOT run `git commit`, `git push`, or create branches/tags; leave changes uncommitted in the working tree for the user to review and approve.\n\
                 4. Verify your work (build, tests, or careful inspection) as thoroughly as this environment allows before marking the task done.\n\
                 5. If more work is needed, set `<done>false</done>` and list concrete remaining steps in `<next_steps>` so the next iteration can continue seamlessly.\n\
                 6. Only when you believe the task is fully complete, set `<done>true</done>` and provide a clear git commit message in `<commit_message>` (an imperative subject line, optionally followed by a blank line and concise body).\n\n",
            );
        }
    }

    if pctx.iteration > 1 {
        out.push_str("## Context From Previous Iteration\n");
        if let Some(summary) = pctx.previous_summary.filter(|s| !s.trim().is_empty()) {
            out.push_str("Previous summary:\n");
            out.push_str(&truncate_utf8(summary.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(next) = pctx.previous_next_steps.filter(|s| !s.trim().is_empty()) {
            out.push_str("Remaining next steps:\n");
            out.push_str(&truncate_utf8(next.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(note) = pctx.feedback_note.filter(|s| !s.trim().is_empty()) {
            out.push_str("Orchestrator note:\n");
            out.push_str(&truncate_utf8(note.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
    }

    if pctx.worktree.is_git_repo {
        out.push_str("## Current Working Tree State (Host Git)\n");
        if pctx.worktree.has_changes() {
            out.push_str("`git status --short`:\n```\n");
            out.push_str(&truncate_utf8(
                pctx.worktree.status_short.trim(),
                MAX_CONTEXT_SECTION_BYTES,
            ));
            out.push_str("\n```\n");
            if !pctx.worktree.diff_stat.trim().is_empty() {
                out.push_str("`git diff --stat`:\n```\n");
                out.push_str(&truncate_utf8(
                    pctx.worktree.diff_stat.trim(),
                    MAX_CONTEXT_SECTION_BYTES,
                ));
                out.push_str("\n```\n");
            }
            out.push('\n');
        } else {
            out.push_str("Working tree is currently clean.\n\n");
        }
    }

    out.push_str(
        "## Required Final Status Block\n\
         End your response with the following exact tag structure so the orchestrator can parse your status:\n\
         <ai_agent_status>\n\
         <done>true or false</done>\n\
         <summary>\n\
         Concise log of what you did in this iteration (files inspected/edited, commands or checks run, and key findings).\n\
         </summary>\n\
         <next_steps>\n\
         Concrete remaining work for the next iteration (leave empty if done is true).\n\
         </next_steps>\n\
         <commit_message>\n\
         Imperative subject line (required when done is true; leave empty if done is false)\n\
         \n\
         Optional body explaining what changed and why.\n\
         </commit_message>\n\
         </ai_agent_status>\n",
    );

    out
}

#[derive(Debug, Deserialize)]
struct YamlIterationStatus {
    done: bool,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    next_steps: Option<String>,
    #[serde(default)]
    commit_message: Option<String>,
}

/// Parses the final `<ai_agent_status>...</ai_agent_status>` block from the agent's stdout.
///
/// Supports the primary XML-tag format (`<done>`, `<summary>`, `<next_steps>`, `<commit_message>`)
/// and falls back to YAML parsing if the agent emitted YAML inside `<ai_agent_status>`.
pub fn parse_iteration_status(output: &str) -> Option<IterationStatus> {
    let close_idx = output.rfind(STATUS_CLOSE_TAG)?;
    let before_close = &output[..close_idx];
    let open_idx = before_close.rfind(STATUS_OPEN_TAG)?;
    let body = &before_close[open_idx + STATUS_OPEN_TAG.len()..];

    if let Some(done_raw) = extract_tag(body, "done") {
        let done = parse_bool_str(&done_raw)?;
        let summary = extract_tag(body, "summary")
            .map(|s| normalize_multiline(&s))
            .unwrap_or_default();
        let next_steps = extract_tag(body, "next_steps").and_then(|s| non_empty_multiline(&s));
        let commit_message =
            extract_tag(body, "commit_message").and_then(|s| non_empty_multiline(&s));

        return Some(IterationStatus {
            done,
            summary,
            next_steps,
            commit_message,
        });
    }

    // Fallback: allow YAML (with optional markdown code fence) inside <ai_agent_status>.
    let yaml_body = strip_code_fence(body.trim());
    let parsed: YamlIterationStatus = serde_yaml::from_str(yaml_body).ok()?;
    Some(IterationStatus {
        done: parsed.done,
        summary: normalize_multiline(&parsed.summary),
        next_steps: parsed.next_steps.and_then(|s| non_empty_multiline(&s)),
        commit_message: parsed.commit_message.and_then(|s| non_empty_multiline(&s)),
    })
}

pub(crate) fn extract_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let rest = &body[start..];
    let end = rest.find(&close)?;
    Some(rest[..end].to_string())
}

pub(crate) fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" => Some(true),
        "false" | "no" => Some(false),
        _ => None,
    }
}

pub(crate) fn normalize_multiline(raw: &str) -> String {
    raw.replace("\r\n", "\n").trim().to_string()
}

pub(crate) fn non_empty_multiline(raw: &str) -> Option<String> {
    let normalized = normalize_multiline(raw);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

pub(crate) fn strip_code_fence(raw: &str) -> &str {
    let Some(after_open) = raw.strip_prefix("```") else {
        return raw;
    };
    let Some(newline_idx) = after_open.find('\n') else {
        return raw;
    };
    let inner = &after_open[newline_idx + 1..];
    inner
        .trim_end()
        .strip_suffix("```")
        .map(str::trim)
        .unwrap_or(raw)
}

pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        if idx + ch.len_utf8() > max_bytes {
            break;
        }
        end = idx + ch.len_utf8();
    }
    format!("{}\n... (truncated)", &s[..end])
}

/// Builds the container `Invocation` for the first iteration (also used by `--dry-run`).
pub fn build_first_invocation(
    config: &Config,
    opts: &AgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
) -> Result<Invocation> {
    validate_agent_options(opts)?;

    let mut container_ctx = ctx.clone();
    container_ctx.is_tty = false;

    let worktree = inspector.snapshot(&container_ctx.cwd);
    let prompt = build_iteration_prompt(&IterationPromptContext {
        agent_name: &opts.name,
        comms_enabled: opts.comms_socket_dir.is_some(),
        teammates: &opts.teammates,
        git_coord: opts.git_coord.as_ref(),
        mcp_servers: &opts.overrides.mcp_servers,
        user_prompt: &opts.prompt,
        iteration: 1,
        max_iterations: opts.max_iterations,
        previous_summary: None,
        previous_next_steps: None,
        feedback_note: None,
        worktree: &worktree,
    });
    let cmd_args =
        build_agent_command_args_with_model(&opts.command, opts.model.as_deref(), &prompt)?;
    let overrides = effective_agent_overrides(opts);
    build_invocation(
        config,
        &opts.command,
        &cmd_args,
        &overrides,
        &container_ctx,
    )
}

/// Runs the autonomous agent loop, invoking the isolated container repeatedly until the agent
/// reports completion with a commit message or `max_iterations` is exhausted.
///
/// Iteration logs are written to `stderr`. Use [`run_agent_loop_with_log`] to capture or tee logs
/// and stream live agent output lines.
pub fn run_agent_loop<F>(
    config: &Config,
    opts: &AgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
    mut runner: F,
) -> Result<AgentRunResult>
where
    F: FnMut(&Invocation) -> Result<RunOutput>,
{
    let mut stderr = io::stderr();
    run_agent_loop_with_log(
        config,
        opts,
        ctx,
        inspector,
        &mut stderr,
        |inv, _on_line| runner(inv),
    )
}

/// Runs the autonomous agent loop while writing a detailed per-iteration activity log to `log`.
///
/// The `runner` receives a live `on_line` callback for streaming stdout lines as the container
/// runs. Any lines outside `<ai_agent_status>...</ai_agent_status>` are logged in real time.
pub fn run_agent_loop_with_log<F>(
    config: &Config,
    opts: &AgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
    log: &mut dyn Write,
    mut runner: F,
) -> Result<AgentRunResult>
where
    F: FnMut(&Invocation, &mut dyn FnMut(&str)) -> Result<RunOutput>,
{
    match run_agent_loop_managed_with_log(
        config,
        opts,
        ctx,
        inspector,
        log,
        None,
        &mut |_iter, _status| {},
        |inv, _cancel, on_line| runner(inv, on_line),
    )? {
        AgentLoopOutcome::Completed(res) => Ok(res),
        AgentLoopOutcome::Stopped { .. } => {
            unreachable!("uncancellable agent loop cannot stop via cancellation")
        }
    }
}

/// Runs the autonomous agent loop with optional cooperative/OS-level cancellation (`cancel`) and
/// per-iteration progress callbacks (`on_iteration`), used by the swarm coordinator supervisor.
#[allow(clippy::too_many_arguments)]
pub fn run_agent_loop_managed_with_log<F, H>(
    config: &Config,
    opts: &AgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
    log: &mut dyn Write,
    cancel: Option<&CancelToken>,
    on_iteration: &mut H,
    runner: F,
) -> Result<AgentLoopOutcome>
where
    F: FnMut(&Invocation, Option<&CancelToken>, &mut dyn FnMut(&str)) -> Result<RunOutput>,
    H: FnMut(usize, Option<&IterationStatus>),
{
    run_agent_loop_managed_with_log_and_tracker(
        config,
        opts,
        ctx,
        inspector,
        log,
        cancel,
        None,
        on_iteration,
        runner,
    )
}

/// Like [`run_agent_loop_managed_with_log`], also recording per-invocation token usage into
/// `usage_tracker` (paired with the worker's `role` label) when provided.
#[allow(clippy::too_many_arguments)]
pub fn run_agent_loop_managed_with_log_and_tracker<F, H>(
    config: &Config,
    opts: &AgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
    log: &mut dyn Write,
    cancel: Option<&CancelToken>,
    usage_tracker: Option<(&TokenUsageTracker, &str)>,
    on_iteration: &mut H,
    mut runner: F,
) -> Result<AgentLoopOutcome>
where
    F: FnMut(&Invocation, Option<&CancelToken>, &mut dyn FnMut(&str)) -> Result<RunOutput>,
    H: FnMut(usize, Option<&IterationStatus>),
{
    validate_agent_options(opts)?;

    let mut container_ctx = ctx.clone();
    container_ctx.is_tty = false;

    let mut current_worktree = inspector.snapshot(&container_ctx.cwd);
    let initial_head = current_worktree.head.clone();
    let initially_dirty = current_worktree.has_changes();
    let base_overrides = effective_agent_overrides(opts);
    let comms_enabled = opts.comms_socket_dir.is_some();
    let log_prefix = if !comms_enabled {
        "[ai agent]".to_string()
    } else if opts.teammates.is_empty() {
        "[ai swarm]".to_string()
    } else {
        format!("[ai swarm:{}]", opts.name)
    };

    let _ = writeln!(log, "{log_prefix} Starting autonomous run");
    let _ = writeln!(log, "{log_prefix}   workdir: {}", container_ctx.cwd.display());
    if comms_enabled {
        let _ = writeln!(log, "{log_prefix}   name: {}", opts.name);
    }
    if let Some(gc) = &opts.git_coord {
        if let Some(branch) = &gc.branch {
            let _ = writeln!(log, "{log_prefix}   branch: {branch}");
        }
    }
    if !opts.teammates.is_empty() {
        let _ = writeln!(
            log,
            "{log_prefix}   teammates: {}",
            opts.teammates.join(", ")
        );
    }
    let _ = writeln!(log, "{log_prefix}   command: {}", opts.command);
    if let Some(model) = opts.model.as_deref() {
        let _ = writeln!(log, "{log_prefix}   model: {model}");
    }
    let _ = writeln!(log, "{log_prefix}   max_iterations: {}", opts.max_iterations);
    let _ = writeln!(
        log,
        "{log_prefix}   prompt: {}",
        single_line_preview(opts.prompt.trim(), 200)
    );
    if initially_dirty {
        let _ = writeln!(
            log,
            "{log_prefix}   warning: working tree already has uncommitted changes"
        );
    }
    let _ = log.flush();

    let mut history = Vec::new();
    let mut previous_summary: Option<String> = None;
    let mut previous_next_steps: Option<String> = None;
    let mut feedback_note: Option<String> = None;
    let mut iterations_completed = 0usize;
    let mut total_token_usage = TokenUsage::default();

    for iteration in 1..=opts.max_iterations {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            let _ = writeln!(log, "{log_prefix} Stopped by coordinator before iteration {iteration}.");
            let _ = log.flush();
            return Ok(AgentLoopOutcome::Stopped {
                iterations_run: iterations_completed,
                summary: previous_summary.unwrap_or_default(),
                token_usage: total_token_usage,
            });
        }

        let iter_prompt = build_iteration_prompt(&IterationPromptContext {
            agent_name: &opts.name,
            comms_enabled,
            teammates: &opts.teammates,
            git_coord: opts.git_coord.as_ref(),
            mcp_servers: &opts.overrides.mcp_servers,
            user_prompt: &opts.prompt,
            iteration,
            max_iterations: opts.max_iterations,
            previous_summary: previous_summary.as_deref(),
            previous_next_steps: previous_next_steps.as_deref(),
            feedback_note: feedback_note.as_deref(),
            worktree: &current_worktree,
        });

        let mut iter_overrides = base_overrides.clone();
        if cancel.is_some() && iter_overrides.docker_container_name.is_none() {
            iter_overrides.docker_container_name = Some(unique_worker_container_name(&opts.name));
        }

        let cmd_args = build_agent_command_args_with_model(
            &opts.command,
            opts.model.as_deref(),
            &iter_prompt,
        )?;
        let invocation = build_invocation(
            config,
            &opts.command,
            &cmd_args,
            &iter_overrides,
            &container_ctx,
        )?;

        let focus = if iteration == 1 {
            "Initial task execution".to_string()
        } else if let Some(note) = feedback_note.as_deref() {
            single_line_preview(note, 200)
        } else if let Some(next) = previous_next_steps.as_deref() {
            single_line_preview(next, 200)
        } else {
            "Continuing from previous iteration".to_string()
        };

        let _ = writeln!(
            log,
            "\n{log_prefix} === Iteration {}/{} ===",
            iteration, opts.max_iterations
        );
        let _ = writeln!(log, "{log_prefix}   focus: {focus}");
        let _ = log.flush();

        let started_at = Instant::now();
        let mut parser = AgyStreamParser::new();
        let mut status_filter = StatusBlockLineFilter::new(STATUS_OPEN_TAG, STATUS_CLOSE_TAG);
        let run_out_res = {
            let mut on_line = |line: &str| {
                parser.push_line_events(line, |event| match event {
                    AgentStreamLine::Text(text_line) => {
                        if let Some(visible) = status_filter.filter_line(text_line) {
                            let _ = writeln!(log, "{log_prefix}   [iter {iteration}] {visible}");
                            let _ = log.flush();
                        }
                    }
                    AgentStreamLine::Activity(activity) => {
                        let _ = writeln!(log, "{log_prefix}   [iter {iteration}] {activity}");
                        let _ = log.flush();
                    }
                });
            };
            runner(&invocation, cancel, &mut on_line)
        };
        let elapsed_secs = started_at.elapsed().as_secs_f64();

        let run_out = match run_out_res {
            Ok(out) => out,
            Err(err) => {
                if let Some((tracker, role)) = usage_tracker {
                    tracker.record(
                        &opts.name,
                        role,
                        &opts.command,
                        iteration,
                        InvocationOutcomeStatus::Failed,
                        elapsed_secs,
                        None,
                        None,
                    );
                }
                return Err(err);
            }
        };

        if cancel.is_some_and(|c| c.is_cancelled()) {
            let agy_out = parser.finish(&run_out.stdout, |_| {});
            if let Some(usage) = agy_out.usage {
                total_token_usage.add_assign(&usage);
                let _ = writeln!(log, "{log_prefix}   tokens: {usage}");
            }
            if let Some((tracker, role)) = usage_tracker {
                tracker.record(
                    &opts.name,
                    role,
                    &opts.command,
                    iteration,
                    InvocationOutcomeStatus::Stopped,
                    elapsed_secs,
                    agy_out.conversation_id,
                    agy_out.usage,
                );
            }
            let _ = writeln!(
                log,
                "{log_prefix}   status: stopped by coordinator after {elapsed_secs:.1}s"
            );
            let _ = log.flush();
            return Ok(AgentLoopOutcome::Stopped {
                iterations_run: iteration,
                summary: previous_summary.unwrap_or_default(),
                token_usage: total_token_usage,
            });
        }

        if !run_out.success {
            let agy_out = parser.finish(&run_out.stdout, |_| {});
            if let Some(usage) = agy_out.usage {
                total_token_usage.add_assign(&usage);
                let _ = writeln!(log, "{log_prefix}   tokens: {usage}");
            }
            if let Some((tracker, role)) = usage_tracker {
                tracker.record(
                    &opts.name,
                    role,
                    &opts.command,
                    iteration,
                    InvocationOutcomeStatus::Failed,
                    elapsed_secs,
                    agy_out.conversation_id,
                    agy_out.usage,
                );
            }
            let code_desc = match run_out.exit_code {
                Some(code) => format!("exit code {code}"),
                None => "terminated by signal".to_string(),
            };
            let _ = writeln!(
                log,
                "{log_prefix}   status: failed ({code_desc}) after {elapsed_secs:.1}s"
            );
            let _ = log.flush();

            let err_source = agy_out
                .error
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!agy_out.text.trim().is_empty()).then_some(agy_out.text.as_str()))
                .unwrap_or(run_out.stdout.as_str());
            let snippet = truncate_utf8(err_source.trim(), 512);
            if snippet.is_empty() {
                bail!(
                    "agent '{}' ('{}') failed on iteration {} ({})",
                    opts.name,
                    opts.command,
                    iteration,
                    code_desc
                );
            } else {
                bail!(
                    "agent '{}' ('{}') failed on iteration {} ({}):\n{}",
                    opts.name,
                    opts.command,
                    iteration,
                    code_desc,
                    snippet
                );
            }
        }

        let agy_out = parser.finish(&run_out.stdout, |text_line| {
            if let Some(visible) = status_filter.filter_line(text_line) {
                let _ = writeln!(log, "{log_prefix}   [iter {iteration}] {visible}");
                let _ = log.flush();
            }
        });
        if let Some(usage) = agy_out.usage {
            total_token_usage.add_assign(&usage);
        }
        if let Some((tracker, role)) = usage_tracker {
            tracker.record(
                &opts.name,
                role,
                &opts.command,
                iteration,
                InvocationOutcomeStatus::Success,
                elapsed_secs,
                agy_out.conversation_id.clone(),
                agy_out.usage,
            );
        }

        let after_worktree = inspector.snapshot(&container_ctx.cwd);
        let parsed = parse_iteration_status(&agy_out.text);
        iterations_completed = iteration;
        history.push(IterationRecord {
            iteration,
            status: parsed.clone(),
            raw_stdout: run_out.stdout.clone(),
            usage: agy_out.usage,
            conversation_id: agy_out.conversation_id.clone(),
        });

        let _ = writeln!(log, "{log_prefix}   duration: {elapsed_secs:.1}s");
        if let Some(usage) = agy_out.usage {
            let _ = writeln!(log, "{log_prefix}   tokens: {usage}");
        }

        match parsed {
            Some(status) if status.done => {
                log_multiline_field_with_prefix(log, &log_prefix, "what the agent did", &status.summary);
                log_worktree_progress_with_prefix(log, &log_prefix, &current_worktree, &after_worktree);

                if let Some(commit_message) = status.commit_message.clone() {
                    let subject = commit_message.lines().next().unwrap_or("");
                    let _ = writeln!(log, "{log_prefix}   status: complete");
                    let _ = writeln!(log, "{log_prefix}   commit subject: {subject}");
                    let _ = log.flush();
                    on_iteration(iteration, Some(&status));

                    let head_moved =
                        initial_head.is_some() && after_worktree.head != initial_head;
                    return Ok(AgentLoopOutcome::Completed(AgentRunResult {
                        iterations_run: iteration,
                        summary: status.summary,
                        commit_message,
                        initially_dirty,
                        head_moved,
                        final_worktree: after_worktree,
                        history,
                        token_usage: total_token_usage,
                    }));
                }

                let _ = writeln!(
                    log,
                    "{log_prefix}   status: incomplete (done reported without a commit message; requesting commit message)"
                );
                let _ = log.flush();

                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = None;
                feedback_note = Some(
                    "You set <done>true</done>, but <commit_message> was empty. Review the working tree changes and return <done>true</done> with a complete git commit message inside <commit_message>.".to_string(),
                );
                on_iteration(iteration, Some(&status));
            }
            Some(status) => {
                log_multiline_field_with_prefix(log, &log_prefix, "what the agent did", &status.summary);
                log_worktree_progress_with_prefix(log, &log_prefix, &current_worktree, &after_worktree);
                let _ = writeln!(log, "{log_prefix}   status: continuing");
                if let Some(next) = &status.next_steps {
                    log_multiline_field_with_prefix(log, &log_prefix, "next steps", next);
                }
                let _ = log.flush();

                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = status.next_steps.clone();
                feedback_note = None;
                on_iteration(iteration, Some(&status));
            }
            None => {
                log_worktree_progress_with_prefix(log, &log_prefix, &current_worktree, &after_worktree);
                let _ = writeln!(
                    log,
                    "{log_prefix}   status: continuing (no <ai_agent_status> block found; reminding agent)"
                );
                let _ = log.flush();

                previous_summary = non_empty_multiline(&truncate_utf8(
                    agy_out.text.trim(),
                    MAX_CONTEXT_SECTION_BYTES,
                ));
                previous_next_steps = None;
                feedback_note = Some(
                    "Your previous response did not end with a valid <ai_agent_status> block. Check the current working tree, finish any remaining work, and end your response with the required <ai_agent_status>...</ai_agent_status> block.".to_string(),
                );
                on_iteration(iteration, None);
            }
        }

        current_worktree = after_worktree;
    }

    let last_detail = previous_next_steps
        .or(previous_summary)
        .unwrap_or_else(|| "no status summary reported".to_string());
    let _ = writeln!(
        log,
        "\n{log_prefix} Stopped: reached max iterations ({}) without completion.",
        opts.max_iterations
    );
    let _ = log.flush();
    bail!(
        "agent did not complete the task within {} iterations (last status: {}). Any partial changes remain in the working tree.",
        opts.max_iterations,
        last_detail
    )
}

fn unique_worker_container_name(agent_name: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let sanitized: String = agent_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() & 0xffff_ffff) as u32)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "ai-swarm-{}-{}-{:x}-{}",
        sanitized,
        std::process::id(),
        nanos,
        seq
    )
}

pub(crate) struct StatusBlockLineFilter {
    open_tag: &'static str,
    close_tag: &'static str,
    in_block: bool,
}

impl StatusBlockLineFilter {
    pub(crate) fn new(open_tag: &'static str, close_tag: &'static str) -> Self {
        Self {
            open_tag,
            close_tag,
            in_block: false,
        }
    }

    pub(crate) fn filter_line(&mut self, line: &str) -> Option<String> {
        let mut rest = line;
        let mut visible = String::new();

        loop {
            if self.in_block {
                if let Some(close_idx) = rest.find(self.close_tag) {
                    self.in_block = false;
                    rest = &rest[close_idx + self.close_tag.len()..];
                } else {
                    break;
                }
            } else if let Some(open_idx) = rest.find(self.open_tag) {
                visible.push_str(&rest[..open_idx]);
                self.in_block = true;
                rest = &rest[open_idx + self.open_tag.len()..];
            } else {
                visible.push_str(rest);
                break;
            }
        }

        let trimmed = visible.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

pub(crate) fn single_line_preview(raw: &str, max_bytes: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= max_bytes {
        return collapsed;
    }
    let mut end = 0;
    for (idx, ch) in collapsed.char_indices() {
        if idx + ch.len_utf8() > max_bytes {
            break;
        }
        end = idx + ch.len_utf8();
    }
    format!("{}...", &collapsed[..end])
}

pub(crate) fn log_multiline_field_with_prefix(
    log: &mut dyn Write,
    prefix: &str,
    label: &str,
    content: &str,
) {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return;
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() == 1 {
        let _ = writeln!(log, "{prefix}   {label}: {}", lines[0]);
    } else {
        let _ = writeln!(log, "{prefix}   {label}:");
        for line in lines {
            let _ = writeln!(log, "{prefix}     {line}");
        }
    }
}

fn log_worktree_progress_with_prefix(
    log: &mut dyn Write,
    prefix: &str,
    before: &WorktreeSnapshot,
    after: &WorktreeSnapshot,
) {
    if !after.is_git_repo {
        return;
    }
    if !after.has_changes() {
        let _ = writeln!(log, "{prefix}   working tree: clean");
        return;
    }
    if before.status_short == after.status_short && before.diff_stat == after.diff_stat {
        let _ = writeln!(
            log,
            "{prefix}   working tree: no new changes detected in this iteration"
        );
        return;
    }
    let _ = writeln!(log, "{prefix}   working tree changes:");
    for line in after.status_short.lines().take(20) {
        let _ = writeln!(log, "{prefix}     {line}");
    }
    let total_lines = after.status_short.lines().count();
    if total_lines > 20 {
        let _ = writeln!(
            log,
            "{prefix}     ... ({} more entries)",
            total_lines - 20
        );
    }
    if !after.diff_stat.is_empty() {
        if let Some(summary_line) = after.diff_stat.lines().last() {
            let trimmed = summary_line.trim();
            if !trimmed.is_empty() {
                let _ = writeln!(log, "{prefix}   diff summary: {trimmed}");
            }
        }
    }
}

/// Configuration for the autonomous merge-conflict resolution agent invoked when
/// merging a swarm branch into the configured target branch encounters conflicts.
#[derive(Debug, Clone)]
pub struct MergeAgentOptions {
    pub command: String,
    pub model: Option<String>,
    pub conflict: MergeConflictContext,
    pub max_iterations: usize,
    pub overrides: InvocationOverrides,
}

/// Returns `InvocationOverrides` wired for the merge-conflict resolution container
/// (read-write merge worktree, shared `.git` mount, and git committer identity).
pub fn effective_merge_agent_overrides(opts: &MergeAgentOptions) -> InvocationOverrides {
    let mut effective = opts.overrides.clone();
    effective.workdir_access = Some(WorkdirAccess::ReadWrite);
    effective.comms_socket_dir = None;
    let git_mount = ExtraMount {
        source: opts.conflict.git_common_dir.clone(),
        target: opts.conflict.git_common_dir.clone(),
        readonly: false,
    };
    if !effective.extra_mounts.contains(&git_mount) {
        effective.extra_mounts.push(git_mount);
    }
    effective.extra_env.insert(
        "ISOLATE_SWARM_TARGET_BRANCH".to_string(),
        opts.conflict.target_branch.clone(),
    );
    effective.extra_env.insert(
        "ISOLATE_SWARM_MERGE_SOURCE".to_string(),
        opts.conflict.source_branch.clone(),
    );
    effective
        .extra_env
        .insert("GIT_AUTHOR_NAME".to_string(), "swarm-merger".to_string());
    effective.extra_env.insert(
        "GIT_AUTHOR_EMAIL".to_string(),
        "swarm-merger@swarm.local".to_string(),
    );
    effective
        .extra_env
        .insert("GIT_COMMITTER_NAME".to_string(), "swarm-merger".to_string());
    effective.extra_env.insert(
        "GIT_COMMITTER_EMAIL".to_string(),
        "swarm-merger@swarm.local".to_string(),
    );
    effective
        .extra_env
        .insert("GIT_CONFIG_COUNT".to_string(), "1".to_string());
    effective
        .extra_env
        .insert("GIT_CONFIG_KEY_0".to_string(), "commit.gpgsign".to_string());
    effective
        .extra_env
        .insert("GIT_CONFIG_VALUE_0".to_string(), "false".to_string());
    effective
}

/// Context used to render the prompt for a merge-conflict resolution iteration.
#[derive(Debug, Clone)]
pub struct MergeConflictPromptContext<'a> {
    pub conflict: &'a MergeConflictContext,
    pub current_conflicted_files: &'a [String],
    pub merge_in_progress: bool,
    pub iteration: usize,
    pub max_iterations: usize,
    pub previous_summary: Option<&'a str>,
    pub previous_next_steps: Option<&'a str>,
    pub feedback_note: Option<&'a str>,
    pub worktree: &'a WorktreeSnapshot,
}

/// Renders the autonomous merge-conflict resolution prompt passed to the merge agent.
pub fn build_merge_conflict_prompt(pctx: &MergeConflictPromptContext<'_>) -> String {
    let c = pctx.conflict;
    let mut out = format!(
        "You are an autonomous merge-resolution agent running inside an isolated container.\n\
         A coding swarm has finished, and merging agent `{agent}`'s branch `{source}` into target branch `{target}` encountered git merge conflicts.\n\
         Your job is to resolve all conflicts cleanly in this temporary merge worktree, verify the merged result, and complete the merge commit.\n\n\
         ## Merge Context\n\
         - Target branch: `{target}` (pre-merge commit `{pre}`)\n\
         - Source branch being merged: `{source}` (from agent `{agent}`)\n",
        agent = c.agent_name,
        source = c.source_branch,
        target = c.target_branch,
        pre = c.pre_merge_head,
    );

    if !c.already_merged.is_empty() {
        let merged_list: Vec<String> = c
            .already_merged
            .iter()
            .map(|(name, br)| format!("`{name}` (`{br}`)"))
            .collect();
        out.push_str(&format!(
            "- Branches already merged into `{}` in this run: {}\n",
            c.target_branch,
            merged_list.join(", ")
        ));
    }

    if !c.source_commits_oneline.trim().is_empty() {
        out.push_str(&format!(
            "- Commits on `{}`:\n```\n{}\n```\n",
            c.source_branch,
            truncate_utf8(c.source_commits_oneline.trim(), MAX_CONTEXT_SECTION_BYTES)
        ));
    }

    if !pctx.current_conflicted_files.is_empty() {
        out.push_str("- Currently conflicted files:\n");
        for f in pctx.current_conflicted_files {
            out.push_str(&format!("  - `{f}`\n"));
        }
    } else if pctx.merge_in_progress {
        out.push_str("- No unmerged paths remain, but `MERGE_HEAD` is still active (the merge commit has not been created yet).\n");
    }
    out.push('\n');

    out.push_str(&format!(
        "## Iteration\nIteration {} of {}.\n\n",
        pctx.iteration, pctx.max_iterations
    ));

    out.push_str(&format!(
        "## Rules\n\
         1. Inspect the conflicted files and git history (`git status`, `git diff`, `git log HEAD..MERGE_HEAD`, `git log MERGE_HEAD..HEAD`) to understand both sides.\n\
         2. Resolve every conflict cleanly so the intended behavior of both `{target}` and `{source}` is preserved, with zero leftover conflict markers (`<<<<<<<`, `=======`, `>>>>>>>`).\n\
         3. Verify the merged code (build, tests, or careful inspection) as thoroughly as this environment allows before committing.\n\
         4. Stage all resolved files (`git add ...`) and complete the merge commit (`git commit --no-edit` or `git commit -m \"...\"`).\n\
         5. Do NOT run `git merge --abort`, `git reset --hard`, `git push`, or discard commits from either `{target}` or `{source}`.\n\
         6. Only set `<done>true</done>` once all conflicts are resolved, the merge commit is created, and `git status` is clean.\n\n",
        target = c.target_branch,
        source = c.source_branch,
    ));

    if pctx.iteration > 1 {
        out.push_str("## Context From Previous Iteration\n");
        if let Some(summary) = pctx.previous_summary.filter(|s| !s.trim().is_empty()) {
            out.push_str("Previous summary:\n");
            out.push_str(&truncate_utf8(summary.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(next) = pctx.previous_next_steps.filter(|s| !s.trim().is_empty()) {
            out.push_str("Remaining next steps:\n");
            out.push_str(&truncate_utf8(next.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(note) = pctx.feedback_note.filter(|s| !s.trim().is_empty()) {
            out.push_str("Orchestrator note:\n");
            out.push_str(&truncate_utf8(note.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
    }

    if pctx.worktree.is_git_repo {
        out.push_str("## Current Working Tree State (Host Git)\n");
        if pctx.worktree.has_changes() {
            out.push_str("`git status --short`:\n```\n");
            out.push_str(&truncate_utf8(
                pctx.worktree.status_short.trim(),
                MAX_CONTEXT_SECTION_BYTES,
            ));
            out.push_str("\n```\n\n");
        } else {
            out.push_str("Working tree is currently clean.\n\n");
        }
    }

    out.push_str(
        "## Required Final Status Block\n\
         End your response with the following exact tag structure so the orchestrator can parse your status:\n\
         <ai_agent_status>\n\
         <done>true or false</done>\n\
         <summary>\n\
         Concise description of how you resolved the merge conflicts and what checks you ran.\n\
         </summary>\n\
         <next_steps>\n\
         Concrete remaining work for the next iteration (leave empty if done is true).\n\
         </next_steps>\n\
         <commit_message>\n\
         Optional short summary of the merge commit.\n\
         </commit_message>\n\
         </ai_agent_status>\n",
    );

    out
}

/// Runs the autonomous merge-conflict resolution agent loop against `opts.conflict.workdir`
/// until all conflicts are resolved, the merge commit is completed, and git post-conditions pass.
pub fn run_merge_agent_loop_with_log<F>(
    config: &Config,
    opts: &MergeAgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
    log: &mut dyn Write,
    runner: F,
) -> Result<MergeResolutionResult>
where
    F: FnMut(&Invocation, &mut dyn FnMut(&str)) -> Result<RunOutput>,
{
    run_merge_agent_loop_with_log_and_tracker(config, opts, ctx, inspector, log, None, runner)
}

/// Like [`run_merge_agent_loop_with_log`], also recording per-invocation token usage into
/// `usage_tracker` when provided.
pub fn run_merge_agent_loop_with_log_and_tracker<F>(
    config: &Config,
    opts: &MergeAgentOptions,
    ctx: &HostContext,
    inspector: &dyn WorktreeInspector,
    log: &mut dyn Write,
    usage_tracker: Option<&TokenUsageTracker>,
    mut runner: F,
) -> Result<MergeResolutionResult>
where
    F: FnMut(&Invocation, &mut dyn FnMut(&str)) -> Result<RunOutput>,
{
    validate_agent_command(&opts.command)?;
    if opts.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }

    let mut container_ctx = ctx.clone();
    container_ctx.cwd = opts.conflict.workdir.clone();
    container_ctx.is_tty = false;

    let overrides = effective_merge_agent_overrides(opts);
    let merge_agent_label = format!("merge:{}", opts.conflict.agent_name);
    let log_prefix = format!("[ai swarm:{merge_agent_label}]");

    let _ = writeln!(
        log,
        "\n{log_prefix} Resolving merge conflict for '{}' -> '{}'",
        opts.conflict.source_branch, opts.conflict.target_branch
    );
    let _ = writeln!(
        log,
        "{log_prefix}   workdir: {}",
        container_ctx.cwd.display()
    );
    if !opts.conflict.conflicted_files.is_empty() {
        let _ = writeln!(
            log,
            "{log_prefix}   conflicted files: {}",
            opts.conflict.conflicted_files.join(", ")
        );
    }
    let _ = writeln!(
        log,
        "{log_prefix}   max_iterations: {}",
        opts.max_iterations
    );
    let _ = log.flush();

    let mut current_worktree = inspector.snapshot(&container_ctx.cwd);
    let mut previous_summary: Option<String> = None;
    let mut previous_next_steps: Option<String> = None;
    let mut feedback_note: Option<String> = None;

    for iteration in 1..=opts.max_iterations {
        let cur_conflicts = conflicted_files(&container_ctx.cwd);
        let cur_in_progress = is_merge_in_progress(&container_ctx.cwd);
        let iter_prompt = build_merge_conflict_prompt(&MergeConflictPromptContext {
            conflict: &opts.conflict,
            current_conflicted_files: &cur_conflicts,
            merge_in_progress: cur_in_progress,
            iteration,
            max_iterations: opts.max_iterations,
            previous_summary: previous_summary.as_deref(),
            previous_next_steps: previous_next_steps.as_deref(),
            feedback_note: feedback_note.as_deref(),
            worktree: &current_worktree,
        });

        let cmd_args = build_agent_command_args_with_model(
            &opts.command,
            opts.model.as_deref(),
            &iter_prompt,
        )?;
        let invocation = build_invocation(
            config,
            &opts.command,
            &cmd_args,
            &overrides,
            &container_ctx,
        )?;

        let _ = writeln!(
            log,
            "\n{log_prefix} === Merge Iteration {}/{} ===",
            iteration, opts.max_iterations
        );
        let _ = log.flush();

        let started_at = Instant::now();
        let mut parser = AgyStreamParser::new();
        let mut status_filter = StatusBlockLineFilter::new(STATUS_OPEN_TAG, STATUS_CLOSE_TAG);
        let run_out_res = {
            let mut on_line = |line: &str| {
                parser.push_line_events(line, |event| match event {
                    AgentStreamLine::Text(text_line) => {
                        if let Some(visible) = status_filter.filter_line(text_line) {
                            let _ = writeln!(log, "{log_prefix}   [iter {iteration}] {visible}");
                            let _ = log.flush();
                        }
                    }
                    AgentStreamLine::Activity(activity) => {
                        let _ = writeln!(log, "{log_prefix}   [iter {iteration}] {activity}");
                        let _ = log.flush();
                    }
                });
            };
            runner(&invocation, &mut on_line)
        };
        let elapsed_secs = started_at.elapsed().as_secs_f64();

        let run_out = match run_out_res {
            Ok(out) => out,
            Err(err) => {
                if let Some(tracker) = usage_tracker {
                    tracker.record(
                        &merge_agent_label,
                        "merger",
                        &opts.command,
                        iteration,
                        InvocationOutcomeStatus::Failed,
                        elapsed_secs,
                        None,
                        None,
                    );
                }
                return Err(err);
            }
        };

        if !run_out.success {
            let agy_out = parser.finish(&run_out.stdout, |_| {});
            if let Some(usage) = agy_out.usage {
                let _ = writeln!(log, "{log_prefix}   tokens: {usage}");
            }
            if let Some(tracker) = usage_tracker {
                tracker.record(
                    &merge_agent_label,
                    "merger",
                    &opts.command,
                    iteration,
                    InvocationOutcomeStatus::Failed,
                    elapsed_secs,
                    agy_out.conversation_id,
                    agy_out.usage,
                );
            }
            let code_desc = match run_out.exit_code {
                Some(code) => format!("exit code {code}"),
                None => "terminated by signal".to_string(),
            };
            let _ = writeln!(
                log,
                "{log_prefix}   status: failed ({code_desc}) after {elapsed_secs:.1}s"
            );
            let _ = log.flush();
            let err_source = agy_out
                .error
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!agy_out.text.trim().is_empty()).then_some(agy_out.text.as_str()))
                .unwrap_or(run_out.stdout.as_str());
            let snippet = truncate_utf8(err_source.trim(), 512);
            if snippet.is_empty() {
                bail!(
                    "merge agent ('{}') failed on iteration {} ({})",
                    opts.command,
                    iteration,
                    code_desc
                );
            } else {
                bail!(
                    "merge agent ('{}') failed on iteration {} ({}):\n{}",
                    opts.command,
                    iteration,
                    code_desc,
                    snippet
                );
            }
        }

        let agy_out = parser.finish(&run_out.stdout, |text_line| {
            if let Some(visible) = status_filter.filter_line(text_line) {
                let _ = writeln!(log, "{log_prefix}   [iter {iteration}] {visible}");
                let _ = log.flush();
            }
        });
        if let Some(tracker) = usage_tracker {
            tracker.record(
                &merge_agent_label,
                "merger",
                &opts.command,
                iteration,
                InvocationOutcomeStatus::Success,
                elapsed_secs,
                agy_out.conversation_id.clone(),
                agy_out.usage,
            );
        }

        let after_worktree = inspector.snapshot(&container_ctx.cwd);
        let parsed = parse_iteration_status(&agy_out.text);
        let _ = writeln!(log, "{log_prefix}   duration: {elapsed_secs:.1}s");
        if let Some(usage) = agy_out.usage {
            let _ = writeln!(log, "{log_prefix}   tokens: {usage}");
        }

        match parsed {
            Some(status) if status.done => {
                log_multiline_field_with_prefix(
                    log,
                    &log_prefix,
                    "what the merge agent did",
                    &status.summary,
                );
                log_worktree_progress_with_prefix(
                    log,
                    &log_prefix,
                    &current_worktree,
                    &after_worktree,
                );

                let after_conflicts = conflicted_files(&container_ctx.cwd);
                let after_in_progress = is_merge_in_progress(&container_ctx.cwd);
                let validation_err = if !after_conflicts.is_empty() {
                    Some(format!(
                        "Unresolved merge conflicts remain in: {}. Resolve all conflict markers, stage the files with `git add`, and complete the merge commit.",
                        after_conflicts.join(", ")
                    ))
                } else if after_in_progress {
                    Some(
                        "All conflicts appear resolved, but the merge commit has not been finalized yet (`MERGE_HEAD` is still present). Stage your resolved files (`git add ...`) and run `git commit --no-edit` to complete the merge."
                            .to_string(),
                    )
                } else if !is_git_ancestor(
                    &container_ctx.cwd,
                    &opts.conflict.source_branch,
                    "HEAD",
                ) {
                    Some(format!(
                        "Branch '{}' is not merged into HEAD (the merge may have been aborted or reset). Run `git merge {}`, resolve all conflicts cleanly, and commit the merge.",
                        opts.conflict.source_branch, opts.conflict.source_branch
                    ))
                } else if !is_git_ancestor(
                    &container_ctx.cwd,
                    &opts.conflict.pre_merge_head,
                    "HEAD",
                ) {
                    Some(format!(
                        "Previous target commit '{}' is no longer an ancestor of HEAD. Do not rewrite or discard existing commits on '{}'.",
                        opts.conflict.pre_merge_head, opts.conflict.target_branch
                    ))
                } else if after_worktree.has_changes() {
                    Some(
                        "The merge worktree still has uncommitted changes. Clean up temporary files or commit your resolved changes so `git status` is clean."
                            .to_string(),
                    )
                } else {
                    None
                };

                if let Some(reason) = validation_err {
                    let _ = writeln!(
                        log,
                        "{log_prefix}   status: incomplete ({})",
                        single_line_preview(&reason, 200)
                    );
                    let _ = log.flush();
                    previous_summary = non_empty_multiline(&status.summary);
                    previous_next_steps = None;
                    feedback_note = Some(reason);
                } else {
                    let _ = writeln!(log, "{log_prefix}   status: merge conflict resolved");
                    let _ = log.flush();
                    return Ok(MergeResolutionResult {
                        iterations_run: iteration,
                        summary: status.summary,
                    });
                }
            }
            Some(status) => {
                log_multiline_field_with_prefix(
                    log,
                    &log_prefix,
                    "what the merge agent did",
                    &status.summary,
                );
                log_worktree_progress_with_prefix(
                    log,
                    &log_prefix,
                    &current_worktree,
                    &after_worktree,
                );
                let _ = writeln!(log, "{log_prefix}   status: continuing");
                if let Some(next) = &status.next_steps {
                    log_multiline_field_with_prefix(log, &log_prefix, "next steps", next);
                }
                let _ = log.flush();
                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = status.next_steps;
                feedback_note = None;
            }
            None => {
                log_worktree_progress_with_prefix(
                    log,
                    &log_prefix,
                    &current_worktree,
                    &after_worktree,
                );
                let _ = writeln!(
                    log,
                    "{log_prefix}   status: continuing (no <ai_agent_status> block found; reminding merge agent)"
                );
                let _ = log.flush();
                previous_summary = non_empty_multiline(&truncate_utf8(
                    agy_out.text.trim(),
                    MAX_CONTEXT_SECTION_BYTES,
                ));
                previous_next_steps = None;
                feedback_note = Some(
                    "Your previous response did not end with a valid <ai_agent_status> block. Verify conflict resolution, ensure the merge commit is complete, and end your response with <ai_agent_status>...</ai_agent_status>."
                        .to_string(),
                );
            }
        }

        current_worktree = after_worktree;
    }

    let last_detail = feedback_note
        .or(previous_next_steps)
        .or(previous_summary)
        .unwrap_or_else(|| "no status summary reported".to_string());
    let _ = writeln!(
        log,
        "\n{log_prefix} Stopped: reached max iterations ({}) without completing merge conflict resolution.",
        opts.max_iterations
    );
    let _ = log.flush();
    bail!(
        "merge agent did not resolve conflicts for '{}' within {} iterations (last status: {})",
        opts.conflict.source_branch,
        opts.max_iterations,
        last_detail
    )
}
