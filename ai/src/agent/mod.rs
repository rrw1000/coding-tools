pub mod git;

use crate::agent::git::{WorktreeInspector, WorktreeSnapshot};
use crate::isolate::config::Config;
use crate::isolate::runner::{
    build_invocation, HostContext, Invocation, InvocationOverrides, RunOutput,
};
use anyhow::{bail, Result};
use serde::Deserialize;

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

/// Validates agent options before launching any container.
pub fn validate_agent_options(opts: &AgentOptions) -> Result<()> {
    validate_agent_command(&opts.command)?;
    if opts.prompt.trim().is_empty() {
        bail!("PROMPT cannot be empty");
    }
    if opts.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    Ok(())
}

/// Builds the command-specific non-interactive CLI arguments for an agent iteration.
pub fn build_agent_command_args(cmd_name: &str, prompt: &str) -> Result<Vec<String>> {
    validate_agent_command(cmd_name)?;
    Ok(vec![
        "--dangerously-skip-permissions".to_string(),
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
    pub prompt: String,
    pub max_iterations: usize,
    pub overrides: InvocationOverrides,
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
         Concise summary of what was accomplished in this iteration.\n\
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

fn extract_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let rest = &body[start..];
    let end = rest.find(&close)?;
    Some(rest[..end].to_string())
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" => Some(true),
        "false" | "no" => Some(false),
        _ => None,
    }
}

fn normalize_multiline(raw: &str) -> String {
    raw.replace("\r\n", "\n").trim().to_string()
}

fn non_empty_multiline(raw: &str) -> Option<String> {
    let normalized = normalize_multiline(raw);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn strip_code_fence(raw: &str) -> &str {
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

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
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
        user_prompt: &opts.prompt,
        iteration: 1,
        max_iterations: opts.max_iterations,
        previous_summary: None,
        previous_next_steps: None,
        feedback_note: None,
        worktree: &worktree,
    });
    let cmd_args = build_agent_command_args(&opts.command, &prompt)?;
    build_invocation(
        config,
        &opts.command,
        &cmd_args,
        &opts.overrides,
        &container_ctx,
    )
}

/// Runs the autonomous agent loop, invoking the isolated container repeatedly until the agent
/// reports completion with a commit message or `max_iterations` is exhausted.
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
    validate_agent_options(opts)?;

    let mut container_ctx = ctx.clone();
    container_ctx.is_tty = false;

    let initial_worktree = inspector.snapshot(&container_ctx.cwd);
    let initial_head = initial_worktree.head.clone();
    let initially_dirty = initial_worktree.has_changes();

    eprintln!(
        "[ai agent] Starting autonomous run in '{}' using '{}' (max {} iterations)",
        container_ctx.cwd.display(),
        opts.command,
        opts.max_iterations
    );
    if initially_dirty {
        eprintln!("[ai agent] Warning: working tree already has uncommitted changes");
    }

    let mut history = Vec::new();
    let mut previous_summary: Option<String> = None;
    let mut previous_next_steps: Option<String> = None;
    let mut feedback_note: Option<String> = None;

    for iteration in 1..=opts.max_iterations {
        let worktree = if iteration == 1 {
            initial_worktree.clone()
        } else {
            inspector.snapshot(&container_ctx.cwd)
        };

        let iter_prompt = build_iteration_prompt(&IterationPromptContext {
            user_prompt: &opts.prompt,
            iteration,
            max_iterations: opts.max_iterations,
            previous_summary: previous_summary.as_deref(),
            previous_next_steps: previous_next_steps.as_deref(),
            feedback_note: feedback_note.as_deref(),
            worktree: &worktree,
        });

        let cmd_args = build_agent_command_args(&opts.command, &iter_prompt)?;
        let invocation = build_invocation(
            config,
            &opts.command,
            &cmd_args,
            &opts.overrides,
            &container_ctx,
        )?;

        eprintln!(
            "[ai agent] Iteration {}/{}...",
            iteration, opts.max_iterations
        );
        let run_out = runner(&invocation)?;
        if !run_out.success {
            let code_desc = match run_out.exit_code {
                Some(code) => format!("exit code {code}"),
                None => "terminated by signal".to_string(),
            };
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

        let parsed = parse_iteration_status(&run_out.stdout);
        history.push(IterationRecord {
            iteration,
            status: parsed.clone(),
            raw_stdout: run_out.stdout.clone(),
        });

        match parsed {
            Some(status) if status.done => {
                if let Some(commit_message) = status.commit_message {
                    eprintln!(
                        "[ai agent] Iteration {}/{} complete.",
                        iteration, opts.max_iterations
                    );
                    let final_worktree = inspector.snapshot(&container_ctx.cwd);
                    let head_moved =
                        initial_head.is_some() && final_worktree.head != initial_head;
                    return Ok(AgentRunResult {
                        iterations_run: iteration,
                        summary: status.summary,
                        commit_message,
                        initially_dirty,
                        head_moved,
                        final_worktree,
                        history,
                    });
                }

                eprintln!(
                    "[ai agent] Iteration {}/{}: agent reported done without a commit message; requesting commit message.",
                    iteration, opts.max_iterations
                );
                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = None;
                feedback_note = Some(
                    "You set <done>true</done>, but <commit_message> was empty. Review the working tree changes and return <done>true</done> with a complete git commit message inside <commit_message>.".to_string(),
                );
            }
            Some(status) => {
                let first_line = status.summary.lines().next().unwrap_or("in progress");
                eprintln!(
                    "[ai agent] Iteration {}/{} incomplete: {}",
                    iteration, opts.max_iterations, first_line
                );
                previous_summary = non_empty_multiline(&status.summary);
                previous_next_steps = status.next_steps;
                feedback_note = None;
            }
            None => {
                eprintln!(
                    "[ai agent] Iteration {}/{}: no <ai_agent_status> block found; continuing.",
                    iteration, opts.max_iterations
                );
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
    }

    let last_detail = previous_next_steps
        .or(previous_summary)
        .unwrap_or_else(|| "no status summary reported".to_string());
    bail!(
        "agent did not complete the task within {} iterations (last status: {}). Any partial changes remain in the working tree.",
        opts.max_iterations,
        last_detail
    )
}
