use crate::cli::AgentKind;
use crate::deps::{format_dependency_outline, DependencyAnalysis};
use crate::git::LoadedDiff;
use crate::tree::format_tree_outline;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const MAX_AGENT_DIFF_CHARS: usize = 40_000;

/// Configuration for running an external coding agent (`agy` or `pi`).
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub kind: Option<AgentKind>,
    /// Strictly CLI/env-configured binary override (never set via HTTP).
    pub bin_override: Option<PathBuf>,
    pub timeout_secs: u64,
}

impl AgentConfig {
    pub fn is_configured(&self) -> bool {
        self.kind.is_some()
    }
}

/// Lifecycle status of the coding agent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    NotConfigured,
    Idle,
    Running,
    Completed,
    Failed,
}

/// A single structured insight produced by the coding agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInsight {
    pub title: String,
    pub category: String,
    pub severity: String,
    pub explanation: String,
    pub file: Option<String>,
    pub line: Option<usize>,
}

/// Parsed output payload from a coding agent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInsightsReport {
    pub agent: String,
    pub overview: String,
    pub insights: Vec<AgentInsight>,
    pub raw_output: String,
    pub parsed_as_json: bool,
    pub generated_at: String,
}

/// Public HTTP state representation for `/api/agent-insights`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentState {
    pub status: AgentStatus,
    pub agent: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub error: Option<String>,
    pub report: Option<AgentInsightsReport>,
}

impl AgentState {
    pub fn initial(config: &AgentConfig) -> Self {
        match config.kind {
            Some(kind) => Self {
                status: AgentStatus::Idle,
                agent: Some(kind.as_str().to_string()),
                started_at: None,
                completed_at: None,
                error: None,
                report: None,
            },
            None => Self {
                status: AgentStatus::NotConfigured,
                agent: None,
                started_at: None,
                completed_at: None,
                error: None,
                report: None,
            },
        }
    }
}

/// Build non-interactive CLI arguments for `agy` or `pi`.
pub fn build_agent_args(kind: AgentKind, prompt: &str) -> Vec<String> {
    match kind {
        AgentKind::Agy => vec![
            "--output-format".to_string(),
            "text".to_string(),
            "--print".to_string(),
            prompt.to_string(),
        ],
        AgentKind::Pi => vec![
            "--no-session".to_string(),
            "--print".to_string(),
            prompt.to_string(),
        ],
    }
}

/// Resolve the executable path/name to spawn for the configured agent.
pub fn resolve_agent_binary(config: &AgentConfig) -> Option<OsString> {
    let kind = config.kind?;
    if let Some(ref custom) = config.bin_override {
        Some(custom.as_os_str().to_os_string())
    } else {
        Some(OsString::from(kind.as_str()))
    }
}

/// Construct a budgeted diff review prompt for the coding agent.
pub fn build_agent_prompt(diff: &LoadedDiff, deps: &DependencyAnalysis) -> String {
    let mut prompt = String::new();
    prompt.push_str(
        "You are reviewing a git diff in read-only mode. Do NOT modify any files or run destructive commands.\n\
         Analyze the changes below and provide concrete, high-signal engineering insights (potential bugs, edge cases, security/safety risks, architecture observations, performance impacts, missing tests, or notable positives).\n\n\
         Respond with a single JSON object (no surrounding commentary if possible) matching this schema:\n\
         {\n  \
           \"overview\": \"2-3 sentence overall assessment of the diff\",\n  \
           \"insights\": [\n    \
             {\n      \
               \"title\": \"Short descriptive title\",\n      \
               \"category\": \"bug|risk|security|architecture|performance|testing|maintainability|suggestion\",\n      \
               \"severity\": \"high|medium|low|info\",\n      \
               \"explanation\": \"Clear, concrete explanation and recommendation\",\n      \
               \"file\": \"exact/changed/file/path or null\",\n      \
               \"line\": 42\n    \
             }\n  \
           ]\n\
         }\n\n",
    );

    prompt.push_str(&format!(
        "Repository: {}\nTarget: {} ({}..{})\nHead commit: {} - {}\nFiles changed: {} (+{} -{})\n\n",
        diff.metadata.repo_name,
        diff.metadata.target_input,
        diff.metadata.base_short_sha,
        diff.metadata.head_short_sha,
        diff.metadata.head_commit.short_sha,
        diff.metadata.head_commit.subject,
        diff.stats.files_changed,
        diff.stats.additions,
        diff.stats.deletions
    ));

    if diff.metadata.commits.len() > 1 {
        prompt.push_str("Commits in range:\n");
        for c in diff.metadata.commits.iter().take(20) {
            prompt.push_str(&format!("- {} {}\n", c.short_sha, c.subject));
        }
        prompt.push('\n');
    }

    prompt.push_str("Changed files tree:\n");
    prompt.push_str(&format_tree_outline(&diff.tree));
    prompt.push('\n');

    prompt.push_str(&format_dependency_outline(deps));
    prompt.push('\n');

    prompt.push_str("Unified diff:\n");
    if diff.raw_diff.len() <= MAX_AGENT_DIFF_CHARS {
        prompt.push_str(&diff.raw_diff);
    } else {
        let mut end = MAX_AGENT_DIFF_CHARS;
        while end > 0 && !diff.raw_diff.is_char_boundary(end) {
            end -= 1;
        }
        prompt.push_str(&diff.raw_diff[..end]);
        prompt.push_str(&format!(
            "\n\n[Diff truncated after {end} bytes out of {} total bytes]\n",
            diff.raw_diff.len()
        ));
    }

    prompt
}

/// Invoke the configured coding agent asynchronously without a shell.
pub async fn run_coding_agent(
    config: &AgentConfig,
    repo_root: &Path,
    diff: &LoadedDiff,
    deps: &DependencyAnalysis,
) -> Result<AgentInsightsReport> {
    let kind = config
        .kind
        .ok_or_else(|| anyhow!("no coding agent configured (pass --agent agy or --agent pi)"))?;
    let bin = resolve_agent_binary(config)
        .ok_or_else(|| anyhow!("unable to resolve coding agent binary"))?;
    let prompt = build_agent_prompt(diff, deps);
    let args = build_agent_args(kind, &prompt);

    let child = Command::new(&bin)
        .args(&args)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "failed to launch coding agent '{}' (binary: '{}'). Ensure it is installed and on PATH.",
                kind.as_str(),
                bin.to_string_lossy()
            )
        })?;

    let timeout_secs = config.timeout_secs.max(5);
    let output = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow!(
                "coding agent '{}' timed out after {} seconds",
                kind.as_str(),
                timeout_secs
            )
        })?
        .with_context(|| format!("failed waiting for coding agent '{}'", kind.as_str()))?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let snippet: String = detail.chars().take(600).collect();
        bail!(
            "coding agent '{}' exited with status {}{}",
            kind.as_str(),
            code,
            if snippet.is_empty() {
                String::new()
            } else {
                format!(": {snippet}")
            }
        );
    }

    let valid_files: HashSet<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
    Ok(parse_agent_output(kind.as_str(), &stdout, &valid_files))
}

#[derive(Deserialize)]
struct RawAgentPayload {
    #[serde(default)]
    overview: String,
    #[serde(default)]
    insights: Vec<RawAgentInsight>,
}

#[derive(Deserialize)]
struct RawAgentInsight {
    #[serde(default)]
    title: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    severity: String,
    #[serde(default)]
    explanation: String,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    line: Option<usize>,
}

/// Parse coding agent output (structured JSON, stream-json NDJSON, fenced JSON, or markdown fallback).
pub fn parse_agent_output(
    agent_name: &str,
    raw_output: &str,
    valid_files: &HashSet<&str>,
) -> AgentInsightsReport {
    let trimmed = raw_output.trim();
    let generated_at = Utc::now().to_rfc3339();

    // First, if output looks like NDJSON stream-json from agy/pi, extract the assistant text
    let effective_text = extract_stream_json_text(trimmed).unwrap_or_else(|| trimmed.to_string());

    if let Some(payload) = try_parse_json_payload(&effective_text) {
        let insights = payload
            .insights
            .into_iter()
            .map(|item| {
                let normalized_file = item
                    .file
                    .as_deref()
                    .and_then(|f| normalize_valid_file(f, valid_files));
                AgentInsight {
                    title: if item.title.trim().is_empty() {
                        "Insight".to_string()
                    } else {
                        item.title.trim().to_string()
                    },
                    category: normalize_category(&item.category),
                    severity: normalize_severity(&item.severity),
                    explanation: item.explanation.trim().to_string(),
                    file: normalized_file,
                    line: item.line.filter(|&l| l > 0),
                }
            })
            .collect();

        return AgentInsightsReport {
            agent: agent_name.to_string(),
            overview: if payload.overview.trim().is_empty() {
                format!("Insights generated by `{agent_name}`.")
            } else {
                payload.overview.trim().to_string()
            },
            insights,
            raw_output: raw_output.to_string(),
            parsed_as_json: true,
            generated_at,
        };
    }

    // Graceful markdown / plain text fallback
    let insights = parse_markdown_fallback(&effective_text, valid_files);
    let overview = effective_text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('-') && !l.starts_with('*'))
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("Analysis returned by `{agent_name}`."));

    AgentInsightsReport {
        agent: agent_name.to_string(),
        overview,
        insights,
        raw_output: raw_output.to_string(),
        parsed_as_json: false,
        generated_at,
    }
}

fn try_parse_json_payload(text: &str) -> Option<RawAgentPayload> {
    if let Ok(p) = serde_json::from_str::<RawAgentPayload>(text) {
        if !p.insights.is_empty() || !p.overview.is_empty() {
            return Some(p);
        }
    }
    // Check fenced ```json ... ``` blocks
    if let Some(fenced) = extract_fenced_json(text) {
        if let Ok(p) = serde_json::from_str::<RawAgentPayload>(fenced) {
            if !p.insights.is_empty() || !p.overview.is_empty() {
                return Some(p);
            }
        }
    }
    // Fallback: slice from first `{` to last `}`
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end > start {
            if let Ok(p) = serde_json::from_str::<RawAgentPayload>(&text[start..=end]) {
                if !p.insights.is_empty() || !p.overview.is_empty() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn extract_fenced_json(text: &str) -> Option<&str> {
    for marker in ["```json", "```JSON", "```"] {
        if let Some(start) = text.find(marker) {
            let after_marker = &text[start + marker.len()..];
            let body = after_marker
                .strip_prefix('\n')
                .or_else(|| after_marker.strip_prefix("\r\n"))
                .unwrap_or(after_marker);
            if let Some(end) = body.find("```") {
                return Some(body[..end].trim());
            }
        }
    }
    None
}

fn extract_stream_json_text(raw: &str) -> Option<String> {
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < 2 {
        return None;
    }
    let mut parsed_any_event = false;
    let mut chunks = Vec::new();
    for line in lines {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            return None;
        };
        if let Some(obj) = val.as_object() {
            if obj.contains_key("type") || obj.contains_key("result") {
                parsed_any_event = true;
                if let Some(res) = obj.get("result").and_then(|v| v.as_str()) {
                    chunks.push(res.to_string());
                } else if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                    chunks.push(text.to_string());
                } else if let Some(msg) = obj.get("message") {
                    if let Some(content) = msg.get("content").and_then(|v| v.as_array()) {
                        for item in content {
                            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                chunks.push(t.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    if parsed_any_event && !chunks.is_empty() {
        Some(chunks.join("\n"))
    } else {
        None
    }
}

fn parse_markdown_fallback(text: &str, valid_files: &HashSet<&str>) -> Vec<AgentInsight> {
    let mut insights = Vec::new();
    let mut current_title: Option<String> = None;
    let mut current_lines: Vec<String> = Vec::new();

    let flush = |title: &mut Option<String>,
                 body_lines: &mut Vec<String>,
                 out: &mut Vec<AgentInsight>| {
        if let Some(t) = title.take() {
            let explanation = body_lines.join("\n").trim().to_string();
            body_lines.clear();
            let combined = format!("{t}\n{explanation}");
            let (file, line) = find_first_mentioned_file(&combined, valid_files);
            out.push(AgentInsight {
                title: t,
                category: infer_category(&combined),
                severity: infer_severity(&combined),
                explanation,
                file,
                line,
            });
        }
    };

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if let Some(heading) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            flush(&mut current_title, &mut current_lines, &mut insights);
            current_title = Some(heading.trim().to_string());
        } else if (trimmed.starts_with("- ") || trimmed.starts_with("* "))
            && current_title.is_none()
        {
            let bullet = trimmed[2..].trim();
            if !bullet.is_empty() {
                let (file, line) = find_first_mentioned_file(bullet, valid_files);
                let title: String = bullet.chars().take(80).collect();
                insights.push(AgentInsight {
                    title,
                    category: infer_category(bullet),
                    severity: infer_severity(bullet),
                    explanation: bullet.to_string(),
                    file,
                    line,
                });
            }
        } else if current_title.is_some() {
            current_lines.push(raw_line.to_string());
        }
    }
    flush(&mut current_title, &mut current_lines, &mut insights);

    if insights.is_empty() && !text.trim().is_empty() {
        let (file, line) = find_first_mentioned_file(text, valid_files);
        insights.push(AgentInsight {
            title: "Agent Analysis".to_string(),
            category: "suggestion".to_string(),
            severity: "info".to_string(),
            explanation: text.trim().to_string(),
            file,
            line,
        });
    }

    insights
}

fn normalize_valid_file(candidate: &str, valid_files: &HashSet<&str>) -> Option<String> {
    let cleaned = candidate
        .trim()
        .trim_matches('`')
        .trim_start_matches("./")
        .trim_start_matches("a/")
        .trim_start_matches("b/");
    if cleaned.is_empty() {
        return None;
    }
    if valid_files.contains(cleaned) {
        return Some(cleaned.to_string());
    }
    // Strip trailing :line if included in file field
    if let Some((path_part, _)) = cleaned.rsplit_once(':') {
        if valid_files.contains(path_part) {
            return Some(path_part.to_string());
        }
    }
    None
}

fn find_first_mentioned_file(
    text: &str,
    valid_files: &HashSet<&str>,
) -> (Option<String>, Option<usize>) {
    // Prefer longest matching paths first to avoid partial matches
    let mut sorted_paths: Vec<&str> = valid_files.iter().copied().collect();
    sorted_paths.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for path in sorted_paths {
        if let Some(pos) = text.find(path) {
            let after = &text[pos + path.len()..];
            let line = after
                .strip_prefix(':')
                .and_then(|rest| {
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    digits.parse::<usize>().ok()
                })
                .filter(|&l| l > 0);
            return (Some(path.to_string()), line);
        }
    }
    (None, None)
}

fn normalize_category(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "bug" | "risk" | "security" | "architecture" | "performance" | "testing"
        | "maintainability" | "suggestion" | "style" => lower,
        "" => "suggestion".to_string(),
        other => other.to_string(),
    }
}

fn normalize_severity(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "high" | "critical" | "error" => "high".to_string(),
        "medium" | "warning" | "warn" => "medium".to_string(),
        "low" => "low".to_string(),
        _ => "info".to_string(),
    }
}

fn infer_category(text: &str) -> String {
    let l = text.to_ascii_lowercase();
    if l.contains("security") || l.contains("xss") || l.contains("injection") || l.contains("secret") {
        "security".to_string()
    } else if l.contains("bug") || l.contains("panic") || l.contains("crash") || l.contains("race") {
        "bug".to_string()
    } else if l.contains("perf") || l.contains("latency") || l.contains("memory") {
        "performance".to_string()
    } else if l.contains("test") {
        "testing".to_string()
    } else if l.contains("architect") || l.contains("coupling") || l.contains("module") {
        "architecture".to_string()
    } else if l.contains("risk") || l.contains("breaking") {
        "risk".to_string()
    } else {
        "suggestion".to_string()
    }
}

fn infer_severity(text: &str) -> String {
    let l = text.to_ascii_lowercase();
    if l.contains("critical") || l.contains("high severity") || l.contains("vulnerability") {
        "high".to_string()
    } else if l.contains("warning") || l.contains("medium") || l.contains("potential bug") || l.contains("risk") {
        "medium".to_string()
    } else {
        "info".to_string()
    }
}
