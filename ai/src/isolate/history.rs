use crate::isolate::config::{Config, ToolName, WorkdirAccess};
use crate::isolate::runner::{
    build_invocation, shell_escape, ExtraMount, HostContext, Invocation, InvocationOverrides,
    RunOutput,
};
use crate::project::{InteractionKind, IsolateSessionRecord, RecordedInteraction};
use crate::usage::parse_agent_output;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Container-side directory where the host-owned temporary session capture directory is mounted.
pub const RECORD_CONTAINER_DIR: &str = "/run/isolate-record";

const AGY_BRAIN_SUBDIR: &str = "agy-brain";
const PI_SESSIONS_SUBDIR: &str = "pi-sessions";
const BASELINE_FILENAME: &str = "baseline.tsv";

const SUMMARY_OPEN_TAG: &str = "<ai_session_summary>";
const SUMMARY_CLOSE_TAG: &str = "</ai_session_summary>";
const MAX_SUMMARY_TRANSCRIPT_BYTES: usize = 24 * 1024;
const MAX_ASSISTANT_SNIPPET_BYTES: usize = 600;
const MAX_FALLBACK_ITEM_CHARS: usize = 240;

static RECORD_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Structured transcript data extracted from an isolated agent session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedSession {
    /// Agent conversation or session identifier, when available.
    pub conversation_id: Option<String>,
    /// Ordered user prompts and question-response interactions suitable for replay.
    pub interactions: Vec<RecordedInteraction>,
    /// Chronological dialogue excerpt (including agent questions/responses) fed to the summariser.
    pub transcript_context: String,
}

impl CapturedSession {
    /// Returns `true` if at least one user prompt or question response was captured.
    pub fn has_interactions(&self) -> bool {
        !self.interactions.is_empty()
    }
}

/// RAII host-side capture directory wired into an isolated `agy` or `pi` container so session
/// transcripts survive container exit without modifying host `$HOME`.
#[derive(Debug)]
pub struct SessionRecorder {
    tool: ToolName,
    temp_dir: PathBuf,
    resume_mode: bool,
    explicit_pi_session_dir: bool,
    home: PathBuf,
}

impl SessionRecorder {
    /// Creates a private `0700` host capture directory for `tool`.
    pub fn new(tool: ToolName, user_args: &[String], ctx: &HostContext) -> Result<Self> {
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
        let seq = RECORD_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_dir = base.join(format!(
            "ai-isolate-record-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&temp_dir).with_context(|| {
            format!(
                "failed to create session recording directory '{}'",
                temp_dir.display()
            )
        })?;
        fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed to set permissions on session recording directory '{}'",
                temp_dir.display()
            )
        })?;

        match tool {
            ToolName::Agy => {
                fs::create_dir_all(temp_dir.join(AGY_BRAIN_SUBDIR)).with_context(|| {
                    format!(
                        "failed to create agy capture subdirectory in '{}'",
                        temp_dir.display()
                    )
                })?;
            }
            ToolName::Pi => {
                fs::create_dir_all(temp_dir.join(PI_SESSIONS_SUBDIR)).with_context(|| {
                    format!(
                        "failed to create pi capture subdirectory in '{}'",
                        temp_dir.display()
                    )
                })?;
            }
            ToolName::Other => {}
        }

        let resume_mode = match tool {
            ToolName::Agy => is_resuming_agy_session(user_args),
            ToolName::Pi => is_resuming_pi_session(user_args),
            ToolName::Other => false,
        };
        let explicit_pi_session_dir = tool == ToolName::Pi && has_explicit_pi_session_dir(user_args);

        Ok(Self {
            tool,
            temp_dir,
            resume_mode,
            explicit_pi_session_dir,
            home: ctx.home.clone(),
        })
    }

    /// Returns the host-side temporary capture directory path.
    pub fn host_dir(&self) -> &Path {
        &self.temp_dir
    }

    /// Applies the bind mount, environment variables, and container startup wiring needed to
    /// capture session transcripts into `self.temp_dir`.
    pub fn apply_to_overrides(&self, overrides: &mut InvocationOverrides) {
        if !self.tool.is_agent() {
            return;
        }
        if self.tool == ToolName::Pi && self.explicit_pi_session_dir {
            return;
        }

        overrides.extra_mounts.push(ExtraMount {
            source: self.temp_dir.clone(),
            target: PathBuf::from(RECORD_CONTAINER_DIR),
            readonly: false,
        });

        match self.tool {
            ToolName::Agy => {
                let agy_cli_dir = self.home.join(".gemini").join("antigravity-cli");
                let agy_brain_dir = agy_cli_dir.join("brain");
                let record_brain = format!("{RECORD_CONTAINER_DIR}/{AGY_BRAIN_SUBDIR}");
                let baseline_file = format!("{RECORD_CONTAINER_DIR}/{BASELINE_FILENAME}");

                let cli_esc = shell_escape(&agy_cli_dir.to_string_lossy());
                let brain_esc = shell_escape(&agy_brain_dir.to_string_lossy());
                let record_esc = shell_escape(&record_brain);
                let baseline_esc = shell_escape(&baseline_file);

                let snippet = if self.resume_mode {
                    format!(
                        "mkdir -p {cli_esc} {record_esc}; \
                         if [ -d {brain_esc} ]; then \
                           (cp -RL {brain_esc}/. {record_esc} 2>/dev/null || true); \
                           chmod -R u+w {record_esc} 2>/dev/null || true; \
                           : > {baseline_esc}; \
                           for _f in {record_esc}/*/.system_generated/logs/transcript_full.jsonl {record_esc}/*/.system_generated/logs/transcript.jsonl; do \
                             [ -f \"$_f\" ] || continue; \
                             printf '%s\\t%s\\n' \"$_f\" \"$(wc -l < \"$_f\" | tr -d ' ')\" >> {baseline_esc}; \
                           done; \
                           rm -rf {brain_esc}; \
                         fi; \
                         ln -s {record_esc} {brain_esc}"
                    )
                } else {
                    format!(
                        "mkdir -p {cli_esc} {record_esc} && rm -rf {brain_esc} && ln -s {record_esc} {brain_esc}"
                    )
                };
                overrides.session_record_script = Some(snippet);
            }
            ToolName::Pi => {
                let record_sessions = format!("{RECORD_CONTAINER_DIR}/{PI_SESSIONS_SUBDIR}");
                overrides.extra_env.insert(
                    "PI_CODING_AGENT_SESSION_DIR".to_string(),
                    record_sessions.clone(),
                );
                if self.resume_mode {
                    let pi_sessions_dir = self.home.join(".pi").join("agent").join("sessions");
                    let src_esc = shell_escape(&pi_sessions_dir.to_string_lossy());
                    let record_esc = shell_escape(&record_sessions);
                    let baseline_esc =
                        shell_escape(&format!("{RECORD_CONTAINER_DIR}/{BASELINE_FILENAME}"));
                    let snippet = format!(
                        "mkdir -p {record_esc}; \
                         if [ -d {src_esc} ]; then \
                           (cp -RL {src_esc}/. {record_esc} 2>/dev/null || true); \
                           chmod -R u+w {record_esc} 2>/dev/null || true; \
                           : > {baseline_esc}; \
                           find {record_esc} -type f -name '*.jsonl' 2>/dev/null | while IFS= read -r _f; do \
                             printf '%s\\t%s\\n' \"$_f\" \"$(wc -l < \"$_f\" | tr -d ' ')\" >> {baseline_esc}; \
                           done; \
                         fi"
                    );
                    overrides.session_record_script = Some(snippet);
                }
            }
            ToolName::Other => {}
        }
    }

    /// Collects and parses any prompts and user responses captured during the container run.
    pub fn collect(&self) -> Result<Option<CapturedSession>> {
        let baseline = load_baseline_map(&self.temp_dir.join(BASELINE_FILENAME));
        match self.tool {
            ToolName::Agy => collect_agy_sessions(&self.temp_dir.join(AGY_BRAIN_SUBDIR), &baseline),
            ToolName::Pi => collect_pi_sessions(&self.temp_dir.join(PI_SESSIONS_SUBDIR), &baseline),
            ToolName::Other => Ok(None),
        }
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn is_resuming_agy_session(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-c" | "--continue" | "-r" | "--resume" | "--conversation"
        ) || a.starts_with("--conversation=")
            || a.starts_with("--resume=")
    })
}

fn is_resuming_pi_session(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-c" | "--continue" | "-r" | "--resume" | "--session" | "--session-id" | "--fork"
        ) || a.starts_with("--session=")
            || a.starts_with("--session-id=")
            || a.starts_with("--fork=")
    })
}

fn has_explicit_pi_session_dir(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--session-dir" || a.starts_with("--session-dir="))
}

fn load_baseline_map(path: &Path) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return map;
    };
    let agy_prefix = format!("{RECORD_CONTAINER_DIR}/{AGY_BRAIN_SUBDIR}/");
    let pi_prefix = format!("{RECORD_CONTAINER_DIR}/{PI_SESSIONS_SUBDIR}/");
    for line in raw.lines() {
        let Some((file_path, count_str)) = line.split_once('\t') else {
            continue;
        };
        let Ok(count) = count_str.trim().parse::<usize>() else {
            continue;
        };
        let rel = file_path
            .strip_prefix(&agy_prefix)
            .or_else(|| file_path.strip_prefix(&pi_prefix))
            .unwrap_or(file_path);
        map.insert(rel.to_string(), count);
    }
    map
}

fn collect_agy_sessions(
    brain_dir: &Path,
    baseline: &BTreeMap<String, usize>,
) -> Result<Option<CapturedSession>> {
    if !brain_dir.is_dir() {
        return Ok(None);
    }

    let mut conv_entries: Vec<(String, PathBuf, usize)> = Vec::new();
    for entry in fs::read_dir(brain_dir).with_context(|| {
        format!(
            "failed to read captured agy brain directory '{}'",
            brain_dir.display()
        )
    })? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let conv_id = entry.file_name().to_string_lossy().into_owned();
        let logs_dir = path.join(".system_generated").join("logs");
        let full_path = logs_dir.join("transcript_full.jsonl");
        let compact_path = logs_dir.join("transcript.jsonl");

        let (chosen_path, rel_key) = if full_path.is_file() {
            (
                full_path,
                format!("{conv_id}/.system_generated/logs/transcript_full.jsonl"),
            )
        } else if compact_path.is_file() {
            (
                compact_path,
                format!("{conv_id}/.system_generated/logs/transcript.jsonl"),
            )
        } else {
            continue;
        };

        let skip_lines = baseline.get(&rel_key).copied().unwrap_or(0);
        conv_entries.push((conv_id, chosen_path, skip_lines));
    }

    if conv_entries.is_empty() {
        return Ok(None);
    }

    let mut sessions: Vec<(String, String, CapturedSession)> = Vec::new();
    for (conv_id, path, skip_lines) in conv_entries {
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut parsed = parse_agy_transcript(&raw, skip_lines);
        if !parsed.has_interactions() {
            continue;
        }
        if parsed.conversation_id.is_none() {
            parsed.conversation_id = Some(conv_id.clone());
        }
        let sort_key = parsed
            .interactions
            .first()
            .and_then(|i| i.timestamp.clone())
            .unwrap_or_else(|| {
                fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(format_utc_timestamp)
                    .unwrap_or_default()
            });
        sessions.push((sort_key, conv_id, parsed));
    }

    if sessions.is_empty() {
        return Ok(None);
    }
    sessions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(Some(merge_captured_sessions(
        sessions.into_iter().map(|(_, _, s)| s).collect(),
    )))
}

fn collect_jsonl_files_recursive(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files_recursive(&path, out);
        } else if path.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
            out.push(path);
        }
    }
}

fn collect_pi_sessions(
    sessions_dir: &Path,
    baseline: &BTreeMap<String, usize>,
) -> Result<Option<CapturedSession>> {
    if !sessions_dir.is_dir() {
        return Ok(None);
    }

    let mut files = Vec::new();
    collect_jsonl_files_recursive(sessions_dir, &mut files);
    if files.is_empty() {
        return Ok(None);
    }

    let mut parsed_sessions: Vec<(String, String, CapturedSession)> = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(sessions_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let skip_lines = baseline.get(&rel).copied().unwrap_or(0);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let parsed = parse_pi_session(&raw, skip_lines);
        if !parsed.has_interactions() {
            continue;
        }
        let sort_key = parsed
            .interactions
            .first()
            .and_then(|i| i.timestamp.clone())
            .unwrap_or_else(|| {
                fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(format_utc_timestamp)
                    .unwrap_or_default()
            });
        parsed_sessions.push((sort_key, rel, parsed));
    }

    if parsed_sessions.is_empty() {
        return Ok(None);
    }
    parsed_sessions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(Some(merge_captured_sessions(
        parsed_sessions.into_iter().map(|(_, _, s)| s).collect(),
    )))
}

fn merge_captured_sessions(mut sessions: Vec<CapturedSession>) -> CapturedSession {
    if sessions.len() == 1 {
        return sessions.pop().expect("len == 1");
    }
    let mut merged = CapturedSession::default();
    for s in sessions {
        if s.conversation_id.is_some() {
            merged.conversation_id = s.conversation_id;
        }
        merged.interactions.extend(s.interactions);
        if !s.transcript_context.trim().is_empty() {
            if !merged.transcript_context.is_empty() {
                merged.transcript_context.push_str("\n\n---\n\n");
            }
            merged.transcript_context.push_str(s.transcript_context.trim());
        }
    }
    merged
}

/// Extracts the clean user prompt text from an `agy` `USER_INPUT` step content, stripping
/// `<USER_REQUEST>` wrappers and trailing `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` tags.
pub fn extract_user_request_text(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    if let Some(start) = normalized.find("<USER_REQUEST>") {
        let after = &normalized[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
    }
    // Strip trailing system metadata blocks if `<USER_REQUEST>` tags were absent.
    let stripped = normalized
        .split("<ADDITIONAL_METADATA>")
        .next()
        .unwrap_or(&normalized);
    stripped.trim().to_string()
}

/// Parses question/answer pairs from an `agy` `ask_question` tool call (`args.questions`) and the
/// corresponding `GENERIC` response step content.
pub fn parse_ask_question_pairs(
    questions_val: &serde_json::Value,
    answer_content: &str,
) -> Vec<(String, String)> {
    let parsed_questions: Vec<String> = match questions_val {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|q| {
                q.get("question")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.replace("\r\n", "\n").trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .collect(),
        serde_json::Value::String(s) => {
            if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(s) {
                arr.iter()
                    .filter_map(|q| {
                        q.get("question")
                            .and_then(serde_json::Value::as_str)
                            .map(|s| s.replace("\r\n", "\n").trim().to_string())
                            .filter(|s| !s.is_empty())
                    })
                    .collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };

    let normalized_answer = answer_content.replace("\r\n", "\n");
    let mut body_lines = Vec::new();
    let mut in_header = true;
    for line in normalized_answer.lines() {
        if in_header
            && (line.starts_with("Created At:")
                || line.starts_with("Completed At:")
                || line.starts_with("Duration:")
                || line.trim().is_empty())
        {
            continue;
        }
        in_header = false;
        body_lines.push(line);
    }

    // Parse numbered `A1: ...`, `A2: ...` answer sections.
    let mut numbered_answers: BTreeMap<usize, String> = BTreeMap::new();
    let mut current_idx: Option<usize> = None;
    for line in &body_lines {
        if let Some((idx, rest)) = parse_numbered_answer_prefix(line) {
            current_idx = Some(idx);
            numbered_answers.insert(idx, rest.trim().to_string());
        } else if let Some(idx) = current_idx {
            if let Some(entry) = numbered_answers.get_mut(&idx) {
                entry.push('\n');
                entry.push_str(line);
            }
        }
    }

    if !numbered_answers.is_empty() {
        let mut pairs = Vec::new();
        for (idx, answer) in numbered_answers {
            let answer_clean = answer.trim().to_string();
            if answer_clean.is_empty() {
                continue;
            }
            let question = parsed_questions
                .get(idx.saturating_sub(1))
                .cloned()
                .unwrap_or_else(|| format!("Question {idx}"));
            pairs.push((question, answer_clean));
        }
        return pairs;
    }

    let fallback_answer = body_lines.join("\n").trim().to_string();
    if fallback_answer.is_empty() {
        return Vec::new();
    }
    let combined_question = if parsed_questions.is_empty() {
        "Prompt".to_string()
    } else {
        parsed_questions.join("\n")
    };
    vec![(combined_question, fallback_answer)]
}

fn parse_numbered_answer_prefix(line: &str) -> Option<(usize, &str)> {
    let rest = line.strip_prefix('A')?;
    let colon = rest.find(':')?;
    let num_str = &rest[..colon];
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let idx: usize = num_str.parse().ok()?;
    if idx == 0 {
        return None;
    }
    Some((idx, &rest[colon + 1..]))
}

/// Parses an `agy` `transcript_full.jsonl` or `transcript.jsonl` document, skipping the first
/// `skip_lines` lines (used when resuming an existing conversation).
pub fn parse_agy_transcript(jsonl: &str, skip_lines: usize) -> CapturedSession {
    let mut steps: Vec<serde_json::Value> = Vec::new();
    for line in jsonl.lines().skip(skip_lines) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            steps.push(val);
        }
    }

    let mut interactions = Vec::new();
    let mut context_lines = Vec::new();

    for (i, step) in steps.iter().enumerate() {
        let step_type = step
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let created_at = step
            .get("created_at")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);

        match step_type {
            "USER_INPUT" => {
                if let Some(content) = step.get("content").and_then(serde_json::Value::as_str) {
                    let prompt = extract_user_request_text(content);
                    if !prompt.is_empty() {
                        interactions.push(RecordedInteraction {
                            kind: InteractionKind::Prompt,
                            timestamp: created_at,
                            text: Some(prompt.clone()),
                            question: None,
                            response: None,
                        });
                        context_lines.push(format!("User prompt:\n{prompt}"));
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(content) = step
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.replace("\r\n", "\n").trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    let snippet = truncate_utf8(&content, MAX_ASSISTANT_SNIPPET_BYTES);
                    context_lines.push(format!("Assistant:\n{snippet}"));
                }

                if let Some(tool_calls) = step.get("tool_calls").and_then(serde_json::Value::as_array) {
                    for (tc_idx, tc) in tool_calls.iter().enumerate() {
                        let name = tc
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        if !is_user_question_tool(name) {
                            continue;
                        }
                        let Some(questions_val) = tc
                            .get("args")
                            .and_then(|a| a.get("questions"))
                        else {
                            continue;
                        };
                        // Find the matching GENERIC tool result step (usually at i + 1 + tc_idx).
                        let answer_step = find_agy_tool_result_step(&steps, i, tc_idx);
                        let Some(ans_step) = answer_step else {
                            continue;
                        };
                        let ans_ts = ans_step
                            .get("created_at")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .or_else(|| created_at.clone());
                        let ans_content = ans_step
                            .get("content")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        for (q, a) in parse_ask_question_pairs(questions_val, ans_content) {
                            interactions.push(RecordedInteraction {
                                kind: InteractionKind::QuestionResponse,
                                timestamp: ans_ts.clone(),
                                text: None,
                                question: Some(q.clone()),
                                response: Some(a.clone()),
                            });
                            context_lines.push(format!("Agent question: {q}\nUser response: {a}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    CapturedSession {
        conversation_id: None,
        interactions,
        transcript_context: context_lines.join("\n\n"),
    }
}

fn find_agy_tool_result_step(
    steps: &[serde_json::Value],
    planner_idx: usize,
    tc_idx: usize,
) -> Option<&serde_json::Value> {
    if let Some(candidate) = steps.get(planner_idx + 1 + tc_idx) {
        if candidate.get("type").and_then(serde_json::Value::as_str) == Some("GENERIC") {
            return Some(candidate);
        }
    }
    // Fallback: search following GENERIC steps until the next PLANNER_RESPONSE or USER_INPUT.
    for candidate in steps.iter().skip(planner_idx + 1) {
        let t = candidate
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if t == "PLANNER_RESPONSE" || t == "USER_INPUT" {
            break;
        }
        if t == "GENERIC" {
            if let Some(content) = candidate.get("content").and_then(serde_json::Value::as_str) {
                if content.contains("\nA1:") || content.starts_with("A1:") {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn is_user_question_tool(name: &str) -> bool {
    matches!(
        name,
        "ask_question"
            | "ask_user"
            | "ask_user_question"
            | "question"
            | "prompt_user"
            | "request_user_input"
    )
}

/// Parses a `pi` JSONL session file (supporting v1/v2/v3 tree entries), returning prompts and
/// user question responses along the active branch.
pub fn parse_pi_session(jsonl: &str, skip_lines: usize) -> CapturedSession {
    let mut conversation_id: Option<String> = None;
    let mut all_entries: Vec<(usize, serde_json::Value)> = Vec::new();
    for (line_idx, line) in jsonl.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(serde_json::Value::as_str) == Some("session") {
            if conversation_id.is_none() {
                conversation_id = val
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string);
            }
            continue;
        }
        all_entries.push((line_idx, val));
    }

    // Reconstruct the active branch from root to the last entry when `id`/`parentId` tree fields
    // are present; otherwise keep chronological order.
    let active_entries: Vec<(usize, serde_json::Value)> =
        reconstruct_pi_active_branch(all_entries);

    let mut interactions = Vec::new();
    let mut context_lines = Vec::new();
    let mut pending_question_tools: HashMap<String, String> = HashMap::new();

    for (line_idx, entry) in active_entries {
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = entry.get("message").and_then(serde_json::Value::as_object) else {
            continue;
        };
        let role = msg
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let ts = entry
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);

        // Even for skipped baseline lines, track pending question tool calls so a response added
        // after resume can still resolve its question text.
        if role == "assistant" {
            if let Some(blocks) = msg.get("content").and_then(serde_json::Value::as_array) {
                for block in blocks {
                    let Some(obj) = block.as_object() else {
                        continue;
                    };
                    if obj.get("type").and_then(serde_json::Value::as_str) == Some("toolCall") {
                        let tool_name = obj
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        if is_user_question_tool(tool_name) {
                            if let Some(id) = obj.get("id").and_then(serde_json::Value::as_str) {
                                let q_text = obj
                                    .get("arguments")
                                    .map(extract_question_text_from_tool_args)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| tool_name.to_string());
                                pending_question_tools.insert(id.to_string(), q_text);
                            }
                        }
                    }
                }
            }
        }

        if line_idx < skip_lines {
            continue;
        }

        match role {
            "user" => {
                let text = extract_pi_content_text(msg.get("content"));
                if !text.is_empty() {
                    interactions.push(RecordedInteraction {
                        kind: InteractionKind::Prompt,
                        timestamp: ts,
                        text: Some(text.clone()),
                        question: None,
                        response: None,
                    });
                    context_lines.push(format!("User prompt:\n{text}"));
                }
            }
            "assistant" => {
                let text = extract_pi_content_text(msg.get("content"));
                if !text.is_empty() {
                    let snippet = truncate_utf8(&text, MAX_ASSISTANT_SNIPPET_BYTES);
                    context_lines.push(format!("Assistant:\n{snippet}"));
                }
            }
            "toolResult" => {
                let tool_call_id = msg
                    .get("toolCallId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let tool_name = msg
                    .get("toolName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if let Some(question) = pending_question_tools.remove(tool_call_id).or_else(|| {
                    is_user_question_tool(tool_name).then(|| tool_name.to_string())
                }) {
                    let response = extract_pi_content_text(msg.get("content"));
                    if !response.is_empty() {
                        interactions.push(RecordedInteraction {
                            kind: InteractionKind::QuestionResponse,
                            timestamp: ts,
                            text: None,
                            question: Some(question.clone()),
                            response: Some(response.clone()),
                        });
                        context_lines.push(format!(
                            "Agent question: {question}\nUser response: {response}"
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    CapturedSession {
        conversation_id,
        interactions,
        transcript_context: context_lines.join("\n\n"),
    }
}

fn reconstruct_pi_active_branch(
    entries: Vec<(usize, serde_json::Value)>,
) -> Vec<(usize, serde_json::Value)> {
    let has_tree_ids = entries
        .iter()
        .any(|(_, v)| v.get("id").and_then(serde_json::Value::as_str).is_some());
    if !has_tree_ids || entries.is_empty() {
        return entries;
    }

    let mut by_id: HashMap<String, usize> = HashMap::new();
    for (idx, (_, val)) in entries.iter().enumerate() {
        if let Some(id) = val.get("id").and_then(serde_json::Value::as_str) {
            by_id.insert(id.to_string(), idx);
        }
    }

    // Start from the last entry that has an `id`.
    let Some(mut cur_idx) = entries
        .iter()
        .rposition(|(_, v)| v.get("id").and_then(serde_json::Value::as_str).is_some())
    else {
        return entries;
    };

    let mut chain_indices = Vec::new();
    let mut visited = std::collections::HashSet::new();
    while visited.insert(cur_idx) {
        chain_indices.push(cur_idx);
        let parent_id = entries[cur_idx]
            .1
            .get("parentId")
            .and_then(serde_json::Value::as_str);
        match parent_id.and_then(|pid| by_id.get(pid).copied()) {
            Some(parent_idx) => cur_idx = parent_idx,
            None => break,
        }
    }
    chain_indices.reverse();
    chain_indices
        .into_iter()
        .map(|i| entries[i].clone())
        .collect()
}

fn extract_pi_content_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.replace("\r\n", "\n").trim().to_string(),
        Some(serde_json::Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                if let Some(obj) = block.as_object() {
                    if obj.get("type").and_then(serde_json::Value::as_str) == Some("text") {
                        if let Some(text) = obj.get("text").and_then(serde_json::Value::as_str) {
                            let clean = text.replace("\r\n", "\n").trim().to_string();
                            if !clean.is_empty() {
                                parts.push(clean);
                            }
                        }
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn extract_question_text_from_tool_args(args: &serde_json::Value) -> String {
    if let Some(q) = args.get("question").and_then(serde_json::Value::as_str) {
        return q.replace("\r\n", "\n").trim().to_string();
    }
    if let Some(prompt) = args.get("prompt").and_then(serde_json::Value::as_str) {
        return prompt.replace("\r\n", "\n").trim().to_string();
    }
    if let Some(questions) = args.get("questions").and_then(serde_json::Value::as_array) {
        let qs: Vec<String> = questions
            .iter()
            .filter_map(|q| {
                q.get("question")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.replace("\r\n", "\n").trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .collect();
        if !qs.is_empty() {
            return qs.join("\n");
        }
    }
    String::new()
}

/// Builds the prompt sent to the non-interactive summarisation agent after an `ai isolate` run.
pub fn build_summary_prompt(command: &str, args: &[String], captured: &CapturedSession) -> String {
    let transcript = if captured.transcript_context.trim().is_empty() {
        format_interactions_for_prompt(&captured.interactions)
    } else {
        captured.transcript_context.clone()
    };
    let bounded = truncate_utf8(transcript.trim(), MAX_SUMMARY_TRANSCRIPT_BYTES);
    let args_line = if args.is_empty() {
        String::new()
    } else {
        format!("Arguments: {}\n", args.join(" "))
    };

    format!(
        "You are summarising an interactive `{command}` coding session so its prompts and user decisions can be recorded in a project YAML file and replayed later.\n\
         {args_line}\n\
         Instructions:\n\
         - Do NOT inspect, modify, or run commands against the workspace. Summarise ONLY from the transcript below.\n\
         - Write a concise, self-contained summary (1 short paragraph or 2-5 bullet points) capturing:\n\
           1. The user's main prompt(s) and goals.\n\
           2. Any clarifying questions asked and the user's specific responses/decisions.\n\
           3. Concrete requirements needed to replay this session later.\n\
         - Wrap your final summary in exact tags:\n\
         {SUMMARY_OPEN_TAG}\n\
         <your concise summary here>\n\
         {SUMMARY_CLOSE_TAG}\n\n\
         ## Captured Session Transcript\n\
         {bounded}\n"
    )
}

fn format_interactions_for_prompt(interactions: &[RecordedInteraction]) -> String {
    let mut parts = Vec::new();
    for item in interactions {
        match item.kind {
            InteractionKind::Prompt => {
                if let Some(ref text) = item.text {
                    parts.push(format!("User prompt:\n{text}"));
                }
            }
            InteractionKind::QuestionResponse => {
                let q = item.question.as_deref().unwrap_or("Prompt");
                let r = item.response.as_deref().unwrap_or("");
                parts.push(format!("Agent question: {q}\nUser response: {r}"));
            }
        }
    }
    parts.join("\n\n")
}

/// Parses the `<ai_session_summary>...</ai_session_summary>` block from the summariser's text
/// response, falling back to the trimmed response text if tags were omitted.
pub fn parse_summary_response(response_text: &str) -> Option<String> {
    let normalized = response_text.replace("\r\n", "\n");
    if let Some(close_idx) = normalized.rfind(SUMMARY_CLOSE_TAG) {
        let before = &normalized[..close_idx];
        if let Some(open_idx) = before.rfind(SUMMARY_OPEN_TAG) {
            let inner = before[open_idx + SUMMARY_OPEN_TAG.len()..].trim();
            if !inner.is_empty() {
                return Some(inner.to_string());
            }
        }
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Produces a clean deterministic summary directly from the recorded prompts and user responses
/// when LLM summarisation is unavailable or fails.
pub fn fallback_summary(captured: &CapturedSession) -> String {
    let mut lines = Vec::new();
    let mut prompt_num = 0usize;
    let mut response_num = 0usize;
    for item in &captured.interactions {
        match item.kind {
            InteractionKind::Prompt => {
                if let Some(ref text) = item.text {
                    prompt_num += 1;
                    lines.push(format!(
                        "- Prompt {prompt_num}: {}",
                        compact_single_line(text, MAX_FALLBACK_ITEM_CHARS)
                    ));
                }
            }
            InteractionKind::QuestionResponse => {
                response_num += 1;
                let q = item
                    .question
                    .as_deref()
                    .map(|s| compact_single_line(s, 120))
                    .unwrap_or_else(|| format!("Question {response_num}"));
                let r = item
                    .response
                    .as_deref()
                    .map(|s| compact_single_line(s, 140))
                    .unwrap_or_default();
                lines.push(format!("- Response to \"{q}\": {r}"));
            }
        }
    }
    if lines.is_empty() {
        "Interactive session recorded with no captured prompts.".to_string()
    } else {
        lines.join("\n")
    }
}

fn compact_single_line(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

/// Builds the non-interactive CLI arguments used to summarise a captured session with `cmd_name`.
pub fn build_summary_command_args(cmd_name: &str, prompt: &str) -> Result<Vec<String>> {
    match ToolName::from_command(cmd_name) {
        ToolName::Agy => Ok(vec![
            "--dangerously-skip-permissions".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--print".to_string(),
            prompt.to_string(),
        ]),
        ToolName::Pi => Ok(vec![
            "--mode".to_string(),
            "json".to_string(),
            "--no-session".to_string(),
            "--no-tools".to_string(),
            "--print".to_string(),
            prompt.to_string(),
        ]),
        ToolName::Other => anyhow::bail!(
            "unsupported command '{}' for session summarisation",
            cmd_name
        ),
    }
}

/// Runs a non-interactive read-only isolated invocation of `cmd_name` to summarise `captured`,
/// falling back to [`fallback_summary`] if the invocation fails or returns no usable text.
///
/// Returns `(summary, used_fallback, optional_warning_message)`.
pub fn summarize_session_with_runner<F>(
    config: &Config,
    cmd_name: &str,
    user_args: &[String],
    base_overrides: &InvocationOverrides,
    ctx: &HostContext,
    captured: &CapturedSession,
    runner: F,
) -> (String, bool, Option<String>)
where
    F: FnOnce(&Invocation) -> Result<RunOutput>,
{
    let prompt = build_summary_prompt(cmd_name, user_args, captured);
    let summary_args = match build_summary_command_args(cmd_name, &prompt) {
        Ok(a) => a,
        Err(err) => {
            return (
                fallback_summary(captured),
                true,
                Some(format!("summarisation skipped: {err}")),
            );
        }
    };

    let mut summary_ctx = ctx.clone();
    summary_ctx.is_tty = false;

    let mut summary_overrides = base_overrides.clone();
    summary_overrides.workdir_access = Some(WorkdirAccess::ReadOnly);
    summary_overrides.session_record_script = None;
    summary_overrides.comms_socket_dir = None;
    summary_overrides.extra_env.remove("PI_CODING_AGENT_SESSION_DIR");
    summary_overrides
        .extra_mounts
        .retain(|m| m.target != Path::new(RECORD_CONTAINER_DIR));

    let invocation = match build_invocation(
        config,
        cmd_name,
        &summary_args,
        &summary_overrides,
        &summary_ctx,
    ) {
        Ok(inv) => inv,
        Err(err) => {
            return (
                fallback_summary(captured),
                true,
                Some(format!("failed to prepare summary invocation: {err}")),
            );
        }
    };

    let run_output = match runner(&invocation) {
        Ok(out) => out,
        Err(err) => {
            return (
                fallback_summary(captured),
                true,
                Some(format!("failed to execute summary invocation: {err}")),
            );
        }
    };

    if !run_output.success {
        return (
            fallback_summary(captured),
            true,
            Some(format!(
                "summary invocation exited with status {:?}",
                run_output.exit_code
            )),
        );
    }

    let parsed = parse_agent_output(&run_output.stdout);
    if let Some(ref err) = parsed.error {
        return (
            fallback_summary(captured),
            true,
            Some(format!("summary agent reported error: {err}")),
        );
    }

    match parse_summary_response(&parsed.text) {
        Some(summary) => (summary, false, None),
        None => (
            fallback_summary(captured),
            true,
            Some("summary agent returned an empty response".to_string()),
        ),
    }
}

/// Builds a ready-to-persist [`IsolateSessionRecord`] from captured session data and a summary.
pub fn build_session_record(
    command: &str,
    user_args: &[String],
    captured: CapturedSession,
    summary: String,
    timestamp: String,
) -> IsolateSessionRecord {
    IsolateSessionRecord {
        timestamp,
        command: command.to_string(),
        args: user_args.to_vec(),
        conversation_id: captured.conversation_id,
        summary,
        interactions: captured.interactions,
    }
}

/// Formats `time` as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_utc_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Converts days since Unix epoch (1970-01-01) to Gregorian `(year, month, day)`.
/// Algorithm by Howard Hinnant (public domain).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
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
