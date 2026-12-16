pub mod git;

use crate::agent::git::{WorktreeInspector, WorktreeSnapshot};
use crate::isolate::config::Config;
use crate::isolate::runner::{
    build_invocation, resolve_commdir, HostContext, Invocation, InvocationOverrides, RunOutput,
    COMMS_CONTAINER_PATH,
};
use anyhow::{bail, Result};
use serde::Deserialize;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

/// Default maximum number of autonomous iterations before stopping.
pub const DEFAULT_MAX_ITERATIONS: usize = 10;

const MAX_CONTEXT_SECTION_BYTES: usize = 4096;
const STATUS_OPEN_TAG: &str = "<ai_agent_status>";
const STATUS_CLOSE_TAG: &str = "</ai_agent_status>";

/// Validates that `cmd_name` is supported by `ai agent`.
///
/// Currently only `agy` is supported; `bash` and other commands are rejected explicitly.
pub fn validate_agent_command(cmd_name: &str) -> Result<()> {
    match cmd_name {
        "agy" => Ok(()),
        "bash" => bail!(
            "command 'bash' is not supported by 'ai agent' (only 'agy' is currently supported)"
        ),
        other => bail!(
            "unsupported agent command '{}': only 'agy' is currently supported",
            other
        ),
    }
}

/// Validates that an agent name is safe for use in `/comms` filenames (`<date>_<time>_<name>.txt`).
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
    resolve_commdir(&opts.commdir)?;
    if opts.prompt.trim().is_empty() {
        bail!("PROMPT cannot be empty");
    }
    if opts.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    Ok(())
}

/// Renders the shared prompt section telling an agent its name and how to communicate
/// with other agents via `/comms`.
pub fn render_comms_prompt_section(agent_name: &str) -> String {
    format!(
        "## Agent Identity & Inter-Agent Communication\n\
         - Your agent name is `{agent_name}`.\n\
         - A shared directory is mounted read-write at `{COMMS_CONTAINER_PATH}` for communicating with other agents.\n\
         - You may drop files into `{COMMS_CONTAINER_PATH}` to announce your existence and to talk to other agents, and read existing files in `{COMMS_CONTAINER_PATH}` left by other agents.\n\
         - Name every file you write in `{COMMS_CONTAINER_PATH}` as `<date>_<time>_{agent_name}.txt` (for example, `2026-12-16_17-05-00_{agent_name}.txt`, e.g. `$(date -u +%Y-%m-%d_%H-%M-%S)_{agent_name}.txt`).\n\
         - Messages may refer to other files in `{COMMS_CONTAINER_PATH}` by filename.\n\n"
    )
}

/// Builds the command-specific non-interactive CLI arguments for an agent iteration.
pub fn build_agent_command_args(cmd_name: &str, prompt: &str) -> Result<Vec<String>> {
    validate_agent_command(cmd_name)?;
    Ok(vec![
        "--dangerously-skip-permissions".to_string(),
        "--add-dir".to_string(),
        COMMS_CONTAINER_PATH.to_string(),
        "--output-format".to_string(),
        "text".to_string(),
        "--print".to_string(),
        prompt.to_string(),
    ])
}

/// Configuration for an autonomous `ai agent` run.
#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub command: String,
    pub name: String,
    pub commdir: PathBuf,
    pub prompt: String,
    pub max_iterations: usize,
    pub overrides: InvocationOverrides,
}

/// Returns `InvocationOverrides` with `comms_dir` set to `opts.commdir`.
pub fn effective_agent_overrides(opts: &AgentOptions) -> InvocationOverrides {
    let mut effective = opts.overrides.clone();
    effective.comms_dir = Some(opts.commdir.clone());
    effective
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
}

/// Final outcome of a completed autonomous `ai agent` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunResult {
    pub iterations_run: usize,
    pub summary: String,
    pub commit_message: String,
    pub initially_dirty: bool,
    pub head_moved: bool,
    pub final_worktree: WorktreeSnapshot,
    pub history: Vec<IterationRecord>,
}

/// Context used to render the prompt for a single iteration.
#[derive(Debug, Clone)]
pub struct IterationPromptContext<'a> {
    pub agent_name: &'a str,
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
    out.push_str(
        "You are an autonomous coding agent running inside an isolated container.\n\
         Your goal is to complete the user's task in the current working directory and prepare a \
         single, clean, cohesive change in the working tree with a git commit message ready for \
         approval by the user.\n\n",
    );

    out.push_str(&render_comms_prompt_section(pctx.agent_name));

    out.push_str("## Task\n");
    out.push_str(pctx.user_prompt.trim());
    out.push_str("\n\n");

    out.push_str(&format!(
        "## Iteration\nIteration {} of {}.\n\n",
        pctx.iteration, pctx.max_iterations
    ));

    out.push_str(
        "## Rules\n\
         1. Make all required edits directly in the current working tree.\n\
         2. Keep the result as a single clean, cohesive change (remove temporary/debug files before finishing).\n\
         3. Do NOT run `git commit`, `git push`, or create branches/tags; leave changes uncommitted in the working tree for the user to review and approve.\n\
         4. Verify your work (build, tests, or careful inspection) as thoroughly as this environment allows before marking the task done.\n\
         5. If more work is needed, set `<done>false</done>` and list concrete remaining steps in `<next_steps>` so the next iteration can continue seamlessly.\n\
         6. Only when you believe the task is fully complete, set `<done>true</done>` and provide a clear git commit message in `<commit_message>` (an imperative subject line, optionally followed by a blank line and concise body).\n\n",
    );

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
        user_prompt: &opts.prompt,
        iteration: 1,
        max_iterations: opts.max_iterations,
        previous_summary: None,
        previous_next_steps: None,
        feedback_note: None,
        worktree: &worktree,
    });
    let cmd_args = build_agent_command_args(&opts.command, &prompt)?;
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
    validate_agent_options(opts)?;

    let mut container_ctx = ctx.clone();
    container_ctx.is_tty = false;

    let mut current_worktree = inspector.snapshot(&container_ctx.cwd);
    let initial_head = current_worktree.head.clone();
    let initially_dirty = current_worktree.has_changes();
    let overrides = effective_agent_overrides(opts);

    let _ = writeln!(log, "[ai agent] Starting autonomous run");
    let _ = writeln!(log, "[ai agent]   workdir: {}", container_ctx.cwd.display());
    let _ = writeln!(
        log,
        "[ai agent]   commdir: {} (mounted as {COMMS_CONTAINER_PATH})",
        opts.commdir.display()
    );
    let _ = writeln!(log, "[ai agent]   name: {}", opts.name);
    let _ = writeln!(log, "[ai agent]   command: {}", opts.command);
    let _ = writeln!(log, "[ai agent]   max_iterations: {}", opts.max_iterations);
    let _ = writeln!(
        log,
        "[ai agent]   prompt: {}",
        single_line_preview(opts.prompt.trim(), 200)
    );
    if initially_dirty {
        let _ = writeln!(
            log,
            "[ai agent]   warning: working tree already has uncommitted changes"
        );
    }
    let _ = log.flush();

    let mut history = Vec::new();
    let mut previous_summary: Option<String> = None;
    let mut previous_next_steps: Option<String> = None;
    let mut feedback_note: Option<String> = None;

    for iteration in 1..=opts.max_iterations {
        let iter_prompt = build_iteration_prompt(&IterationPromptContext {
            agent_name: &opts.name,
            user_prompt: &opts.prompt,
            iteration,
            max_iterations: opts.max_iterations,
            previous_summary: previous_summary.as_deref(),
            previous_next_steps: previous_next_steps.as_deref(),
            feedback_note: feedback_note.as_deref(),
            worktree: &current_worktree,
        });

        let cmd_args = build_agent_command_args(&opts.command, &iter_prompt)?;
        let invocation = build_invocation(
            config,
            &opts.command,
            &cmd_args,
            &overrides,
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
            "\n[ai agent] === Iteration {}/{} ===",
            iteration, opts.max_iterations
        );
        let _ = writeln!(log, "[ai agent]   focus: {focus}");
        let _ = log.flush();

        let started_at = Instant::now();
        let mut streamed_any_line = false;
        let mut status_filter = StatusBlockLineFilter::new(STATUS_OPEN_TAG, STATUS_CLOSE_TAG);
        let run_out = {
            let mut on_line = |line: &str| {
                streamed_any_line = true;
                if let Some(visible) = status_filter.filter_line(line) {
                    let _ = writeln!(log, "[ai agent]   [iter {iteration}] {visible}");
                    let _ = log.flush();
                }
            };
            runner(&invocation, &mut on_line)?
        };
        let elapsed_secs = started_at.elapsed().as_secs_f64();

        if !run_out.success {
            let code_desc = match run_out.exit_code {
                Some(code) => format!("exit code {code}"),
                None => "terminated by signal".to_string(),
            };
            let _ = writeln!(
                log,
                "[ai agent]   status: failed ({code_desc}) after {elapsed_secs:.1}s"
            );
            let _ = log.flush();

            let snippet = truncate_utf8(run_out.stdout.trim(), 512);
            if snippet.is_empty() {
                bail!(
                    "agent command '{}' failed on iteration {} ({})",
                    opts.command,
                    iteration,
                    code_desc
                );
            } else {
                bail!(
                    "agent command '{}' failed on iteration {} ({}):\n{}",
                    opts.command,
                    iteration,
                    code_desc,
                    snippet
                );
            }
        }

        // If the runner did not invoke the live line callback (e.g. buffered runner in tests),
        // log any visible agent narrative lines outside <ai_agent_status> now.
        if !streamed_any_line {
            let mut replay_filter = StatusBlockLineFilter::new(STATUS_OPEN_TAG, STATUS_CLOSE_TAG);
            for line in run_out.stdout.lines() {
                if let Some(visible) = replay_filter.filter_line(line) {
                    let _ = writeln!(log, "[ai agent]   [iter {iteration}] {visible}");
                }
            }
        }

        let after_worktree = inspector.snapshot(&container_ctx.cwd);
        let parsed = parse_iteration_status(&run_out.stdout);
        history.push(IterationRecord {
            iteration,
            status: parsed.clone(),
            raw_stdout: run_out.stdout.clone(),
        });

        let _ = writeln!(log, "[ai agent]   duration: {elapsed_secs:.1}s");

        match parsed {
            Some(status) if status.done => {
                log_multiline_field(log, "what the agent did", &status.summary);
                log_worktree_progress(log, &current_worktree, &after_worktree);

                if let Some(commit_message) = status.commit_message {
                    let subject = commit_message.lines().next().unwrap_or("");
                    let _ = writeln!(log, "[ai agent]   status: complete");
                    let _ = writeln!(log, "[ai agent]   commit subject: {subject}");
                    let _ = log.flush();

                    let head_moved =
                        initial_head.is_some() && after_worktree.head != initial_head;
                    return Ok(AgentRunResult {
                        iterations_run: iteration,
                        summary: status.summary,
                        commit_message,
                        initially_dirty,
                        head_moved,
                        final_worktree: after_worktree,
                        history,
                    });
                }

                let _ = writeln!(
                    log,
                    "[ai agent]   status: incomplete (done reported without a commit message; requesting commit message)"
                );
                let _ = log.flush();

                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = None;
                feedback_note = Some(
                    "You set <done>true</done>, but <commit_message> was empty. Review the working tree changes and return <done>true</done> with a complete git commit message inside <commit_message>.".to_string(),
                );
            }
            Some(status) => {
                log_multiline_field(log, "what the agent did", &status.summary);
                log_worktree_progress(log, &current_worktree, &after_worktree);
                let _ = writeln!(log, "[ai agent]   status: continuing");
                if let Some(next) = &status.next_steps {
                    log_multiline_field(log, "next steps", next);
                }
                let _ = log.flush();

                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = status.next_steps;
                feedback_note = None;
            }
            None => {
                log_worktree_progress(log, &current_worktree, &after_worktree);
                let _ = writeln!(
                    log,
                    "[ai agent]   status: continuing (no <ai_agent_status> block found; reminding agent)"
                );
                let _ = log.flush();

                previous_summary = non_empty_multiline(&truncate_utf8(
                    run_out.stdout.trim(),
                    MAX_CONTEXT_SECTION_BYTES,
                ));
                previous_next_steps = None;
                feedback_note = Some(
                    "Your previous response did not end with a valid <ai_agent_status> block. Check the current working tree, finish any remaining work, and end your response with the required <ai_agent_status>...</ai_agent_status> block.".to_string(),
                );
            }
        }

        current_worktree = after_worktree;
    }

    let last_detail = previous_next_steps
        .or(previous_summary)
        .unwrap_or_else(|| "no status summary reported".to_string());
    let _ = writeln!(
        log,
        "\n[ai agent] Stopped: reached max iterations ({}) without completion.",
        opts.max_iterations
    );
    let _ = log.flush();
    bail!(
        "agent did not complete the task within {} iterations (last status: {}). Any partial changes remain in the working tree.",
        opts.max_iterations,
        last_detail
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

fn log_multiline_field(log: &mut dyn Write, label: &str, content: &str) {
    log_multiline_field_with_prefix(log, "[ai agent]", label, content);
}

fn log_worktree_progress(
    log: &mut dyn Write,
    before: &WorktreeSnapshot,
    after: &WorktreeSnapshot,
) {
    if !after.is_git_repo {
        return;
    }
    if !after.has_changes() {
        let _ = writeln!(log, "[ai agent]   working tree: clean");
        return;
    }
    if before.status_short == after.status_short && before.diff_stat == after.diff_stat {
        let _ = writeln!(
            log,
            "[ai agent]   working tree: no new changes detected in this iteration"
        );
        return;
    }
    let _ = writeln!(log, "[ai agent]   working tree changes:");
    for line in after.status_short.lines().take(20) {
        let _ = writeln!(log, "[ai agent]     {line}");
    }
    let total_lines = after.status_short.lines().count();
    if total_lines > 20 {
        let _ = writeln!(
            log,
            "[ai agent]     ... ({} more entries)",
            total_lines - 20
        );
    }
    if !after.diff_stat.is_empty() {
        if let Some(summary_line) = after.diff_stat.lines().last() {
            let trimmed = summary_line.trim();
            if !trimmed.is_empty() {
                let _ = writeln!(log, "[ai agent]   diff summary: {trimmed}");
            }
        }
    }
}
