use crate::swarm::git::{ReviewContextInspector, ReviewGitContext, ReviewScope};
use crate::swarm::{
    build_agent_command_args_with_model, extract_tag, log_multiline_field_with_prefix,
    non_empty_multiline, normalize_multiline, parse_bool_str, render_comms_prompt_section,
    render_visual_verification_prompt_section, single_line_preview, strip_code_fence,
    truncate_utf8, validate_agent_command, validate_agent_name, StatusBlockLineFilter,
};
use crate::isolate::config::{Config, WorkdirAccess};
use crate::isolate::runner::{
    build_invocation, HostContext, Invocation, InvocationOverrides, RunOutput,
    COMMS_SOCKET_CONTAINER_PATH,
};
use crate::mcp::{render_mcp_prompt_section, McpServerPromptInfo};
use crate::usage::{AgentStreamLine, AgyStreamParser, TokenUsage};
use anyhow::{bail, Result};
use serde::Deserialize;
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

/// Default agent command invoked by `ai review`.
pub const DEFAULT_REVIEW_AGENT: &str = "agy";

/// Default maximum number of autonomous review iterations before stopping.
pub const DEFAULT_REVIEW_MAX_ITERATIONS: usize = 3;

const MAX_CONTEXT_SECTION_BYTES: usize = 4096;
const MAX_REVIEW_DIFF_BYTES: usize = 24 * 1024;
const REVIEW_OPEN_TAG: &str = "<ai_review_status>";
const REVIEW_CLOSE_TAG: &str = "</ai_review_status>";

/// Overall verdict produced by `ai review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approve,
    Comment,
    RequestChanges,
}

impl ReviewVerdict {
    /// Parses a verdict string returned by the reviewer.
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "approve" | "approved" | "lgtm" => Some(Self::Approve),
            "comment" | "comments" => Some(Self::Comment),
            "request_changes" | "changes_requested" | "reject" | "needs_changes" => {
                Some(Self::RequestChanges)
            }
            _ => None,
        }
    }

    /// Human-readable uppercase label for reports and logs.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::Comment => "COMMENT",
            Self::RequestChanges => "REQUEST CHANGES",
        }
    }
}

impl fmt::Display for ReviewVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_label())
    }
}

/// Configuration for an autonomous `ai review` run.
#[derive(Debug, Clone)]
pub struct ReviewOptions {
    pub command: String,
    pub model: Option<String>,
    pub name: String,
    /// Host socket directory mounted at `/run/isolate-comms` for the comms server socket.
    pub comms_socket_dir: PathBuf,
    pub focus: Option<String>,
    pub base_ref: Option<String>,
    pub max_iterations: usize,
    pub overrides: InvocationOverrides,
}

/// Structured status returned by the reviewer at the end of an iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewStatus {
    pub done: bool,
    pub verdict: Option<ReviewVerdict>,
    pub summary: String,
    pub findings: Option<String>,
    pub next_steps: Option<String>,
}

/// Record of a single executed review iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewIterationRecord {
    pub iteration: usize,
    pub status: Option<ReviewStatus>,
    pub raw_stdout: String,
    pub usage: Option<TokenUsage>,
    pub conversation_id: Option<String>,
}

/// Final outcome of a completed `ai review` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRunResult {
    pub iterations_run: usize,
    pub scope: ReviewScope,
    pub verdict: ReviewVerdict,
    pub summary: String,
    pub findings: String,
    pub history: Vec<ReviewIterationRecord>,
    pub token_usage: TokenUsage,
    pub usage_reported: bool,
}

/// Context used to render the prompt for a single review iteration.
#[derive(Debug, Clone)]
pub struct ReviewPromptContext<'a> {
    pub agent_name: &'a str,
    pub focus: Option<&'a str>,
    pub mcp_servers: &'a [McpServerPromptInfo],
    pub iteration: usize,
    pub max_iterations: usize,
    pub previous_summary: Option<&'a str>,
    pub previous_findings: Option<&'a str>,
    pub previous_next_steps: Option<&'a str>,
    pub feedback_note: Option<&'a str>,
    pub git_ctx: &'a ReviewGitContext,
}

/// Validates review options before launching any container.
pub fn validate_review_options(opts: &ReviewOptions) -> Result<()> {
    validate_agent_command(&opts.command)?;
    validate_agent_name(&opts.name)?;
    if opts.comms_socket_dir.as_os_str().is_empty() {
        bail!("comms_socket_dir cannot be empty");
    }
    if opts.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    if let Some(base) = &opts.base_ref {
        if base.trim().is_empty() {
            bail!("--base ref cannot be empty");
        }
    }
    Ok(())
}

/// Returns `InvocationOverrides` with `workdir_access` forced to `WorkdirAccess::ReadOnly`
/// and the comms server Unix socket + `ISOLATE_AGENT_NAME` wired in.
pub fn effective_review_overrides(opts: &ReviewOptions) -> InvocationOverrides {
    let mut effective = opts.overrides.clone();
    effective.workdir_access = Some(WorkdirAccess::ReadOnly);
    effective.comms_socket_dir = Some(opts.comms_socket_dir.clone());
    effective.extra_env.insert(
        "ISOLATE_COMMS_SOCKET".to_string(),
        COMMS_SOCKET_CONTAINER_PATH.to_string(),
    );
    effective
        .extra_env
        .insert("ISOLATE_AGENT_NAME".to_string(), opts.name.clone());
    effective
}

/// Renders the code review prompt passed to the review agent.
pub fn build_review_prompt(pctx: &ReviewPromptContext<'_>) -> String {
    let mut out = String::new();
    out.push_str(
        "You are an expert code reviewer running inside an isolated container.\n\
         Your goal is to perform a thorough, constructive, and actionable code review of the \
         target changes in the current working directory for style, logic, and security issues.\n\n",
    );

    out.push_str(&render_comms_prompt_section(pctx.agent_name, &[]));
    if !pctx.mcp_servers.is_empty() {
        out.push_str(&render_mcp_prompt_section(pctx.mcp_servers));
    }
    out.push_str(render_visual_verification_prompt_section());

    out.push_str(&format!(
        "## Review Target\nScope: {}.\n\n",
        pctx.git_ctx.scope.description()
    ));

    if let Some(focus) = pctx.focus.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("## Review Focus\n");
        out.push_str(focus);
        out.push_str("\n\n");
    }

    out.push_str(&format!(
        "## Iteration\nIteration {} of {}.\n\n",
        pctx.iteration, pctx.max_iterations
    ));

    out.push_str(
        "## Rules\n\
         1. Do NOT modify any files in the working tree or attempt any git write operations (the working directory is mounted read-only; communicate via the `comms` CLI).\n\
         2. Inspect the changed code AND read relevant surrounding files, callers, and tests in the working directory to verify correctness.\n\
         3. Review carefully across all three areas:\n\
            - **Logic**: bugs, edge cases, incorrect assumptions, error handling gaps, concurrency/race conditions, resource leaks, API/contract regressions, and missing tests.\n\
            - **Security**: injection/escaping flaws, untrusted input handling, path traversal, privilege/permission bugs, secrets exposure, and fail-open behavior.\n\
            - **Style**: clarity, idiomatic usage, naming, modularity/structure, unnecessary complexity, dead code, and consistency with the surrounding codebase.\n\
         4. Report concrete findings with category (Logic / Security / Style), severity (Critical / Major / Minor / Suggestion), file paths, line numbers, clear explanations, and suggested fixes.\n\
         5. If you need another pass to finish inspecting files, set `<done>false</done>` and list what remains in `<next_steps>`.\n\
         6. When your review is complete, set `<done>true</done>`, choose `<verdict>` (`approve`, `comment`, or `request_changes`), summarize the changes in `<summary>`, and provide the complete review findings in `<findings>`.\n\n",
    );

    if pctx.iteration > 1 {
        out.push_str("## Context From Previous Iteration\n");
        if let Some(summary) = pctx.previous_summary.filter(|s| !s.trim().is_empty()) {
            out.push_str("Previous summary:\n");
            out.push_str(&truncate_utf8(summary.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(findings) = pctx.previous_findings.filter(|s| !s.trim().is_empty()) {
            out.push_str("Findings collected so far:\n");
            out.push_str(&truncate_utf8(findings.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(next) = pctx.previous_next_steps.filter(|s| !s.trim().is_empty()) {
            out.push_str("Remaining areas to inspect:\n");
            out.push_str(&truncate_utf8(next.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
        if let Some(note) = pctx.feedback_note.filter(|s| !s.trim().is_empty()) {
            out.push_str("Orchestrator note:\n");
            out.push_str(&truncate_utf8(note.trim(), MAX_CONTEXT_SECTION_BYTES));
            out.push_str("\n\n");
        }
    }

    if pctx.git_ctx.is_git_repo {
        out.push_str("## Git Context (Host Git)\n");
        if !pctx.git_ctx.commits.trim().is_empty() {
            out.push_str("Commits:\n```\n");
            out.push_str(&truncate_utf8(
                pctx.git_ctx.commits.trim(),
                MAX_CONTEXT_SECTION_BYTES,
            ));
            out.push_str("\n```\n");
        }
        if !pctx.git_ctx.status_short.trim().is_empty() {
            out.push_str("`git status --short`:\n```\n");
            out.push_str(&truncate_utf8(
                pctx.git_ctx.status_short.trim(),
                MAX_CONTEXT_SECTION_BYTES,
            ));
            out.push_str("\n```\n");
        }
        if !pctx.git_ctx.untracked_files.is_empty() {
            out.push_str("Untracked files (read them directly in the working directory):\n");
            for file in pctx.git_ctx.untracked_files.iter().take(50) {
                out.push_str(&format!("- {file}\n"));
            }
            if pctx.git_ctx.untracked_files.len() > 50 {
                out.push_str(&format!(
                    "- ... ({} more untracked files)\n",
                    pctx.git_ctx.untracked_files.len() - 50
                ));
            }
        }
        if !pctx.git_ctx.diff_stat.trim().is_empty() {
            out.push_str("Diff summary:\n```\n");
            out.push_str(&truncate_utf8(
                pctx.git_ctx.diff_stat.trim(),
                MAX_CONTEXT_SECTION_BYTES,
            ));
            out.push_str("\n```\n");
        }
        if !pctx.git_ctx.diff.trim().is_empty() {
            let truncated = pctx.git_ctx.diff.len() > MAX_REVIEW_DIFF_BYTES;
            out.push_str("Diff:\n```diff\n");
            out.push_str(&truncate_utf8(
                pctx.git_ctx.diff.trim(),
                MAX_REVIEW_DIFF_BYTES,
            ));
            out.push_str("\n```\n");
            if truncated {
                out.push_str(
                    "Note: The diff above was truncated for size. Read files directly or run read-only `git diff` / `git show` inside the working directory to inspect the remaining changes.\n",
                );
            }
        } else if pctx.git_ctx.status_short.trim().is_empty()
            && pctx.git_ctx.commits.trim().is_empty()
        {
            out.push_str("No diff detected; inspect the files in the working directory directly.\n");
        }
        out.push('\n');
    } else {
        out.push_str(
            "## Directory Context\n\
             The target directory is not inside a git repository (or `git` is unavailable). \
             Inspect the files in the current working directory directly.\n\n",
        );
    }

    out.push_str(
        "## Required Final Status Block\n\
         End your response with the following exact tag structure so the orchestrator can parse your review:\n\
         <ai_review_status>\n\
         <done>true or false</done>\n\
         <verdict>approve, comment, or request_changes</verdict>\n\
         <summary>\n\
         Concise overall summary of what changed and your assessment.\n\
         </summary>\n\
         <findings>\n\
         Detailed style, logic, and security findings grouped by category/severity with file paths, line numbers, rationale, and suggested fixes (write 'No issues found.' if clean).\n\
         </findings>\n\
         <next_steps>\n\
         Concrete remaining files or areas to inspect in the next iteration (leave empty if done is true).\n\
         </next_steps>\n\
         </ai_review_status>\n",
    );

    out
}

#[derive(Debug, Deserialize)]
struct YamlReviewStatus {
    done: bool,
    #[serde(default)]
    verdict: Option<String>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    findings: Option<String>,
    #[serde(default)]
    next_steps: Option<String>,
}

/// Parses the final `<ai_review_status>...</ai_review_status>` block from the reviewer's stdout.
///
/// Supports the primary XML-tag format (`<done>`, `<verdict>`, `<summary>`, `<findings>`,
/// `<next_steps>`) and falls back to YAML parsing if the agent emitted YAML inside the block.
pub fn parse_review_status(output: &str) -> Option<ReviewStatus> {
    let close_idx = output.rfind(REVIEW_CLOSE_TAG)?;
    let before_close = &output[..close_idx];
    let open_idx = before_close.rfind(REVIEW_OPEN_TAG)?;
    let body = &before_close[open_idx + REVIEW_OPEN_TAG.len()..];

    if let Some(done_raw) = extract_tag(body, "done") {
        let done = parse_bool_str(&done_raw)?;
        let verdict = extract_tag(body, "verdict").and_then(|v| ReviewVerdict::parse(&v));
        let summary = extract_tag(body, "summary")
            .map(|s| normalize_multiline(&s))
            .unwrap_or_default();
        let findings = extract_tag(body, "findings").and_then(|s| non_empty_multiline(&s));
        let next_steps = extract_tag(body, "next_steps").and_then(|s| non_empty_multiline(&s));

        return Some(ReviewStatus {
            done,
            verdict,
            summary,
            findings,
            next_steps,
        });
    }

    let yaml_body = strip_code_fence(body.trim());
    let parsed: YamlReviewStatus = serde_yaml::from_str(yaml_body).ok()?;
    Some(ReviewStatus {
        done: parsed.done,
        verdict: parsed.verdict.as_deref().and_then(ReviewVerdict::parse),
        summary: normalize_multiline(&parsed.summary),
        findings: parsed.findings.and_then(|s| non_empty_multiline(&s)),
        next_steps: parsed.next_steps.and_then(|s| non_empty_multiline(&s)),
    })
}

/// Builds the container `Invocation` for the first review iteration (also used by `--dry-run`).
pub fn build_first_review_invocation(
    config: &Config,
    opts: &ReviewOptions,
    ctx: &HostContext,
    inspector: &dyn ReviewContextInspector,
) -> Result<Invocation> {
    validate_review_options(opts)?;

    let mut container_ctx = ctx.clone();
    container_ctx.is_tty = false;

    let git_ctx = inspector.inspect(&container_ctx.cwd, opts.base_ref.as_deref())?;
    let prompt = build_review_prompt(&ReviewPromptContext {
        agent_name: &opts.name,
        focus: opts.focus.as_deref(),
        mcp_servers: &opts.overrides.mcp_servers,
        iteration: 1,
        max_iterations: opts.max_iterations,
        previous_summary: None,
        previous_findings: None,
        previous_next_steps: None,
        feedback_note: None,
        git_ctx: &git_ctx,
    });
    let cmd_args =
        build_agent_command_args_with_model(&opts.command, opts.model.as_deref(), &prompt)?;
    let overrides = effective_review_overrides(opts);
    build_invocation(config, &opts.command, &cmd_args, &overrides, &container_ctx)
}

/// Runs the autonomous code review loop, writing progress logs to `stderr`.
pub fn run_review_loop<F>(
    config: &Config,
    opts: &ReviewOptions,
    ctx: &HostContext,
    inspector: &dyn ReviewContextInspector,
    mut runner: F,
) -> Result<ReviewRunResult>
where
    F: FnMut(&Invocation) -> Result<RunOutput>,
{
    let mut stderr = io::stderr();
    run_review_loop_with_log(
        config,
        opts,
        ctx,
        inspector,
        &mut stderr,
        |inv, _on_line| runner(inv),
    )
}

/// Runs the autonomous code review loop while streaming per-iteration activity logs to `log`.
pub fn run_review_loop_with_log<F>(
    config: &Config,
    opts: &ReviewOptions,
    ctx: &HostContext,
    inspector: &dyn ReviewContextInspector,
    log: &mut dyn Write,
    mut runner: F,
) -> Result<ReviewRunResult>
where
    F: FnMut(&Invocation, &mut dyn FnMut(&str)) -> Result<RunOutput>,
{
    validate_review_options(opts)?;

    let mut container_ctx = ctx.clone();
    container_ctx.is_tty = false;

    let git_ctx = inspector.inspect(&container_ctx.cwd, opts.base_ref.as_deref())?;
    let overrides = effective_review_overrides(opts);

    let _ = writeln!(log, "[ai review] Starting code review");
    let _ = writeln!(log, "[ai review]   workdir: {}", container_ctx.cwd.display());
    let _ = writeln!(log, "[ai review]   name: {}", opts.name);
    let _ = writeln!(log, "[ai review]   command: {}", opts.command);
    if let Some(model) = opts.model.as_deref() {
        let _ = writeln!(log, "[ai review]   model: {model}");
    }
    let _ = writeln!(log, "[ai review]   scope: {}", git_ctx.scope.description());
    let _ = writeln!(log, "[ai review]   max_iterations: {}", opts.max_iterations);
    if let Some(focus) = opts.focus.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(
            log,
            "[ai review]   focus: {}",
            single_line_preview(focus, 200)
        );
    }
    let _ = log.flush();

    let mut history = Vec::new();
    let mut previous_summary: Option<String> = None;
    let mut previous_findings: Option<String> = None;
    let mut previous_next_steps: Option<String> = None;
    let mut feedback_note: Option<String> = None;
    let mut total_token_usage = TokenUsage::default();
    let mut usage_reported = false;

    for iteration in 1..=opts.max_iterations {
        let iter_prompt = build_review_prompt(&ReviewPromptContext {
            agent_name: &opts.name,
            focus: opts.focus.as_deref(),
            mcp_servers: &opts.overrides.mcp_servers,
            iteration,
            max_iterations: opts.max_iterations,
            previous_summary: previous_summary.as_deref(),
            previous_findings: previous_findings.as_deref(),
            previous_next_steps: previous_next_steps.as_deref(),
            feedback_note: feedback_note.as_deref(),
            git_ctx: &git_ctx,
        });

        let cmd_args = build_agent_command_args_with_model(
            &opts.command,
            opts.model.as_deref(),
            &iter_prompt,
        )?;
        let invocation =
            build_invocation(config, &opts.command, &cmd_args, &overrides, &container_ctx)?;

        let iter_focus = if iteration == 1 {
            "Initial code review".to_string()
        } else if let Some(note) = feedback_note.as_deref() {
            single_line_preview(note, 200)
        } else if let Some(next) = previous_next_steps.as_deref() {
            single_line_preview(next, 200)
        } else {
            "Continuing code review".to_string()
        };

        let _ = writeln!(
            log,
            "\n[ai review] === Iteration {}/{} ===",
            iteration, opts.max_iterations
        );
        let _ = writeln!(log, "[ai review]   focus: {iter_focus}");
        let _ = log.flush();

        let started_at = Instant::now();
        let mut parser = AgyStreamParser::new();
        let mut status_filter = StatusBlockLineFilter::new(REVIEW_OPEN_TAG, REVIEW_CLOSE_TAG);
        let run_out = {
            let mut on_line = |line: &str| {
                parser.push_line_events(line, |event| match event {
                    AgentStreamLine::Text(text_line) => {
                        if let Some(visible) = status_filter.filter_line(text_line) {
                            let _ = writeln!(log, "[ai review]   [iter {iteration}] {visible}");
                            let _ = log.flush();
                        }
                    }
                    AgentStreamLine::Activity(activity) => {
                        let _ = writeln!(log, "[ai review]   [iter {iteration}] {activity}");
                        let _ = log.flush();
                    }
                });
            };
            runner(&invocation, &mut on_line)?
        };
        let elapsed_secs = started_at.elapsed().as_secs_f64();

        if !run_out.success {
            let agy_out = parser.finish(&run_out.stdout, |_| {});
            if let Some(usage) = agy_out.usage {
                total_token_usage.add_assign(&usage);
                let _ = writeln!(log, "[ai review]   tokens: {usage}");
            }
            let code_desc = match run_out.exit_code {
                Some(code) => format!("exit code {code}"),
                None => "terminated by signal".to_string(),
            };
            let _ = writeln!(
                log,
                "[ai review]   status: failed ({code_desc}) after {elapsed_secs:.1}s"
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
                    "review command '{}' failed on iteration {} ({})",
                    opts.command,
                    iteration,
                    code_desc
                );
            } else {
                bail!(
                    "review command '{}' failed on iteration {} ({}):\n{}",
                    opts.command,
                    iteration,
                    code_desc,
                    snippet
                );
            }
        }

        let agy_out = parser.finish(&run_out.stdout, |text_line| {
            if let Some(visible) = status_filter.filter_line(text_line) {
                let _ = writeln!(log, "[ai review]   [iter {iteration}] {visible}");
                let _ = log.flush();
            }
        });
        if let Some(usage) = agy_out.usage {
            total_token_usage.add_assign(&usage);
            usage_reported = true;
        }

        let parsed = parse_review_status(&agy_out.text);
        history.push(ReviewIterationRecord {
            iteration,
            status: parsed.clone(),
            raw_stdout: run_out.stdout.clone(),
            usage: agy_out.usage,
            conversation_id: agy_out.conversation_id.clone(),
        });

        let _ = writeln!(log, "[ai review]   duration: {elapsed_secs:.1}s");
        if let Some(usage) = agy_out.usage {
            let _ = writeln!(log, "[ai review]   tokens: {usage}");
        }

        match parsed {
            Some(status) if status.done => {
                log_multiline_field_with_prefix(log, "[ai review]", "summary", &status.summary);

                if let Some(verdict) = status.verdict {
                    let findings = status
                        .findings
                        .unwrap_or_else(|| "No issues found.".to_string());
                    let _ = writeln!(log, "[ai review]   verdict: {verdict}");
                    let _ = writeln!(log, "[ai review]   status: complete");
                    let _ = log.flush();

                    return Ok(ReviewRunResult {
                        iterations_run: iteration,
                        scope: git_ctx.scope,
                        verdict,
                        summary: status.summary,
                        findings,
                        history,
                        token_usage: total_token_usage,
                        usage_reported,
                    });
                }

                let _ = writeln!(
                    log,
                    "[ai review]   status: incomplete (done reported without a valid verdict; requesting verdict)"
                );
                let _ = log.flush();

                previous_summary = non_empty_multiline(&status.summary);
                previous_findings = status.findings;
                previous_next_steps = None;
                feedback_note = Some(
                    "You set <done>true</done>, but <verdict> was missing or invalid. Return <done>true</done> with <verdict> set to one of: approve, comment, or request_changes, along with <summary> and <findings>.".to_string(),
                );
            }
            Some(status) => {
                log_multiline_field_with_prefix(log, "[ai review]", "summary", &status.summary);
                let _ = writeln!(log, "[ai review]   status: continuing");
                if let Some(next) = &status.next_steps {
                    log_multiline_field_with_prefix(log, "[ai review]", "next steps", next);
                }
                let _ = log.flush();

                previous_summary = non_empty_multiline(&status.summary);
                previous_findings = status.findings;
                previous_next_steps = status.next_steps;
                feedback_note = None;
            }
            None => {
                let _ = writeln!(
                    log,
                    "[ai review]   status: continuing (no <ai_review_status> block found; reminding reviewer)"
                );
                let _ = log.flush();

                previous_summary = non_empty_multiline(&truncate_utf8(
                    agy_out.text.trim(),
                    MAX_CONTEXT_SECTION_BYTES,
                ));
                previous_next_steps = None;
                feedback_note = Some(
                    "Your previous response did not end with a valid <ai_review_status> block. Finalize your code review and end your response with the required <ai_review_status>...</ai_review_status> block.".to_string(),
                );
            }
        }
    }

    let last_detail = previous_next_steps
        .or(previous_summary)
        .unwrap_or_else(|| "no review status reported".to_string());
    let _ = writeln!(
        log,
        "\n[ai review] Stopped: reached max iterations ({}) without completion.",
        opts.max_iterations
    );
    let _ = log.flush();
    bail!(
        "code review did not complete within {} iterations (last status: {})",
        opts.max_iterations,
        last_detail
    )
}

/// Formats a completed `ReviewRunResult` into a human-readable report.
pub fn format_review_report(result: &ReviewRunResult) -> String {
    let iter_label = if result.iterations_run == 1 {
        "iteration"
    } else {
        "iterations"
    };
    let mut out = format!(
        "=== Code Review ({} {iter_label}) ===\nTarget: {}\nVerdict: {}\n",
        result.iterations_run,
        result.scope.description(),
        result.verdict
    );
    if result.usage_reported {
        out.push_str(&format!("Tokens: {}\n", result.token_usage));
    }
    if !result.summary.trim().is_empty() {
        out.push_str(&format!("\nSummary:\n{}\n", result.summary.trim()));
    }
    if !result.findings.trim().is_empty() {
        out.push_str(&format!("\nFindings:\n{}\n", result.findings.trim()));
    }
    out
}
