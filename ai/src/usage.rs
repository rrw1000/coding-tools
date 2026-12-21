use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

/// Token usage counters reported by an `agy` invocation (`--output-format stream-json` or `json`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thinking_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl TokenUsage {
    /// Normalizes `total_tokens` when omitted by a producer that only reported input/output counts.
    pub fn normalized(mut self) -> Self {
        if self.total_tokens == 0 && (self.input_tokens > 0 || self.output_tokens > 0) {
            self.total_tokens = self.input_tokens.saturating_add(self.output_tokens);
        }
        self
    }

    /// Adds `other` into `self` using saturating arithmetic.
    pub fn add_assign(&mut self, other: &TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(other.thinking_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }

    /// Returns `true` when all token counters are zero.
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.thinking_tokens == 0
            && self.cache_read_tokens == 0
            && self.total_tokens == 0
    }
}

impl fmt::Display for TokenUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "total={} (input={}, output={}, thinking={}, cache_read={})",
            self.total_tokens,
            self.input_tokens,
            self.output_tokens,
            self.thinking_tokens,
            self.cache_read_tokens
        )
    }
}

/// Parsed output of a single `agy` invocation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgyInvocationOutput {
    /// Assistant response text extracted from `stream-json` / `json` (or raw plain-text stdout).
    pub text: String,
    /// Token usage reported for this invocation, if any.
    pub usage: Option<TokenUsage>,
    /// Conversation ID emitted by `agy`, if present.
    pub conversation_id: Option<String>,
    /// Duration reported by `agy`, if present.
    pub duration_seconds: Option<f64>,
    /// Number of model turns reported by `agy`, if present.
    pub num_turns: Option<u64>,
    /// Error message reported inside `agy`'s JSON stream, if present.
    pub error: Option<String>,
}

/// Streaming parser for `agy --output-format stream-json` (with automatic fallback for
/// `--output-format json` and plain-text output).
///
/// Feeds assistant response lines to callers in real time as `text_delta` chunks arrive while
/// extracting `TokenUsage` from the final `result` event (falling back to the sum of per-step
/// `step_update` usages if an invocation terminates or is cancelled before emitting `result`).
#[derive(Debug, Default)]
pub struct AgyStreamParser {
    saw_json_protocol: bool,
    saw_any_line: bool,
    emitted_any_delta: bool,
    line_buf: String,
    accumulated_text: String,
    result_response: Option<String>,
    result_usage: Option<TokenUsage>,
    step_usage: BTreeMap<u64, TokenUsage>,
    anonymous_step_usage: Vec<TokenUsage>,
    conversation_id: Option<String>,
    duration_seconds: Option<f64>,
    num_turns: Option<u64>,
    error: Option<String>,
}

impl AgyStreamParser {
    /// Creates a fresh streaming parser for a single `agy` invocation.
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes a single stdout line from the `agy` process, invoking `on_text_line` for each
    /// completed visible assistant text line.
    pub fn push_line<F>(&mut self, raw_line: &str, mut on_text_line: F)
    where
        F: FnMut(&str),
    {
        self.saw_any_line = true;
        let trimmed = raw_line.trim();

        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(trimmed)
            {
                if self.try_handle_json_object(&map, &mut on_text_line) {
                    return;
                }
            }
        }

        if !self.saw_json_protocol || !trimmed.is_empty() {
            on_text_line(raw_line);
        }
    }

    /// Finalizes parsing once the `agy` process exits.
    ///
    /// If the runner never streamed lines via [`AgyStreamParser::push_line`] (e.g. a buffered test
    /// runner), `raw_stdout` is parsed here so streaming and buffered execution paths behave
    /// identically.
    pub fn finish<F>(mut self, raw_stdout: &str, mut on_text_line: F) -> AgyInvocationOutput
    where
        F: FnMut(&str),
    {
        if !self.saw_any_line {
            for line in raw_stdout.lines() {
                self.push_line(line, &mut on_text_line);
            }
        }

        if !self.line_buf.is_empty() {
            let trailing = self.line_buf.trim_end_matches(['\r', '\n']).to_string();
            self.line_buf.clear();
            on_text_line(&trailing);
        }

        if self.saw_json_protocol && !self.emitted_any_delta {
            if let Some(ref resp) = self.result_response {
                for line in resp.lines() {
                    on_text_line(line);
                }
            }
        }

        let usage = if let Some(u) = self.result_usage {
            Some(u)
        } else if !self.step_usage.is_empty() || !self.anonymous_step_usage.is_empty() {
            let mut sum = TokenUsage::default();
            for u in self.step_usage.values() {
                sum.add_assign(u);
            }
            for u in &self.anonymous_step_usage {
                sum.add_assign(u);
            }
            Some(sum)
        } else {
            None
        };

        let text = if self.saw_json_protocol {
            match self.result_response {
                Some(resp) if !resp.is_empty() => resp,
                Some(_) if !self.accumulated_text.is_empty() => self.accumulated_text,
                Some(resp) => resp,
                None => self.accumulated_text,
            }
        } else {
            raw_stdout.to_string()
        };

        AgyInvocationOutput {
            text,
            usage,
            conversation_id: self.conversation_id,
            duration_seconds: self.duration_seconds,
            num_turns: self.num_turns,
            error: self.error,
        }
    }

    fn try_handle_json_object<F>(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
        on_text_line: &mut F,
    ) -> bool
    where
        F: FnMut(&str),
    {
        if let Some(event) = map.get("event").and_then(serde_json::Value::as_str) {
            let recognized = matches!(event, "init" | "step_update" | "result" | "error")
                || self.saw_json_protocol
                || map.contains_key("conversation_id");
            if !recognized {
                return false;
            }
            self.saw_json_protocol = true;

            if let Some(cid) = map
                .get("conversation_id")
                .and_then(serde_json::Value::as_str)
            {
                if self.conversation_id.is_none() && !cid.is_empty() {
                    self.conversation_id = Some(cid.to_string());
                }
            }

            match event {
                "init" => {}
                "step_update" => {
                    if let Some(step) = map
                        .get("step_update")
                        .and_then(serde_json::Value::as_object)
                    {
                        if let Some(cid) = step
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                        {
                            if self.conversation_id.is_none() && !cid.is_empty() {
                                self.conversation_id = Some(cid.to_string());
                            }
                        }
                        let step_type = step
                            .get("step_type")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        if step_type == "agent_response" {
                            if let Some(delta) = step
                                .get("text_delta")
                                .and_then(serde_json::Value::as_str)
                            {
                                self.push_text_delta(delta, on_text_line);
                            }
                        }
                        if let Some(usage_val) = step.get("usage") {
                            if let Some(usage) = parse_usage_value(usage_val) {
                                if let Some(idx) = step
                                    .get("step_index")
                                    .and_then(serde_json::Value::as_u64)
                                {
                                    self.step_usage.insert(idx, usage);
                                } else {
                                    self.anonymous_step_usage.push(usage);
                                }
                            }
                        }
                    }
                }
                "result" => {
                    if let Some(res) = map.get("result").and_then(serde_json::Value::as_object) {
                        self.ingest_result_fields(res);
                    } else {
                        self.ingest_result_fields(map);
                    }
                }
                "error" => {
                    if let Some(err) = map
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| map.get("message").and_then(serde_json::Value::as_str))
                    {
                        if !err.trim().is_empty() {
                            self.error = Some(err.to_string());
                        }
                    }
                }
                _ => {}
            }
            return true;
        }

        // Single-object `--output-format json` payload:
        // `{"conversation_id":"...","status":"SUCCESS","response":"...","usage":{...}}`
        let looks_like_single_json = (map.contains_key("response") || map.contains_key("usage"))
            && (map.contains_key("conversation_id")
                || map.contains_key("status")
                || (map.contains_key("response") && map.contains_key("usage")));
        if looks_like_single_json {
            self.saw_json_protocol = true;
            self.ingest_result_fields(map);
            return true;
        }

        false
    }

    fn ingest_result_fields(&mut self, obj: &serde_json::Map<String, serde_json::Value>) {
        if let Some(cid) = obj
            .get("conversation_id")
            .and_then(serde_json::Value::as_str)
        {
            if !cid.is_empty() {
                self.conversation_id = Some(cid.to_string());
            }
        }
        if let Some(dur) = obj
            .get("duration_seconds")
            .and_then(serde_json::Value::as_f64)
        {
            self.duration_seconds = Some(dur);
        }
        if let Some(turns) = obj.get("num_turns").and_then(serde_json::Value::as_u64) {
            self.num_turns = Some(turns);
        }
        if let Some(resp) = obj.get("response").and_then(serde_json::Value::as_str) {
            self.result_response = Some(resp.to_string());
        }
        if let Some(err) = obj
            .get("error")
            .and_then(serde_json::Value::as_str)
            .or_else(|| obj.get("error_message").and_then(serde_json::Value::as_str))
        {
            if !err.trim().is_empty() {
                self.error = Some(err.to_string());
            }
        }
        if let Some(usage_val) = obj.get("usage") {
            if let Some(usage) = parse_usage_value(usage_val) {
                self.result_usage = Some(usage);
            }
        }
    }

    fn push_text_delta<F>(&mut self, delta: &str, on_text_line: &mut F)
    where
        F: FnMut(&str),
    {
        if delta.is_empty() {
            return;
        }
        self.emitted_any_delta = true;
        self.accumulated_text.push_str(delta);
        self.line_buf.push_str(delta);
        while let Some(nl) = self.line_buf.find('\n') {
            let line = self.line_buf[..nl].trim_end_matches('\r').to_string();
            self.line_buf.drain(..=nl);
            on_text_line(&line);
        }
    }
}

fn parse_usage_value(val: &serde_json::Value) -> Option<TokenUsage> {
    if !val.is_object() {
        return None;
    }
    serde_json::from_value::<TokenUsage>(val.clone())
        .ok()
        .map(TokenUsage::normalized)
}

/// Convenience helper for parsing complete `agy` stdout without live streaming callbacks.
pub fn parse_agy_output(raw_stdout: &str) -> AgyInvocationOutput {
    AgyStreamParser::new().finish(raw_stdout, |_| {})
}

/// Outcome status of a single recorded agent invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvocationOutcomeStatus {
    Success,
    Failed,
    Stopped,
}

/// Token usage record for a single agent invocation inside `ai swarm`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentInvocationUsage {
    pub sequence: usize,
    pub agent: String,
    pub role: String,
    pub command: String,
    pub iteration: usize,
    pub status: InvocationOutcomeStatus,
    pub duration_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub usage_reported: bool,
    pub usage: TokenUsage,
}

/// Aggregated token usage across all invocations of a single agent instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsageSummary {
    pub role: String,
    pub invocations: usize,
    pub usage: TokenUsage,
}

/// Grand total token usage across an entire `ai swarm` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmTokenTotal {
    pub invocations: usize,
    #[serde(flatten)]
    pub usage: TokenUsage,
}

/// JSON-serializable token usage report emitted when `ai swarm` terminates.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SwarmTokenReport {
    pub invocations: Vec<AgentInvocationUsage>,
    pub by_agent: BTreeMap<String, AgentUsageSummary>,
    pub total: SwarmTokenTotal,
}

impl SwarmTokenReport {
    /// Builds a `SwarmTokenReport` from an ordered list of invocation records.
    pub fn from_invocations(invocations: Vec<AgentInvocationUsage>) -> Self {
        let mut by_agent: BTreeMap<String, AgentUsageSummary> = BTreeMap::new();
        let mut total = SwarmTokenTotal::default();

        for inv in &invocations {
            total.invocations += 1;
            total.usage.add_assign(&inv.usage);

            let entry = by_agent
                .entry(inv.agent.clone())
                .or_insert_with(|| AgentUsageSummary {
                    role: inv.role.clone(),
                    invocations: 0,
                    usage: TokenUsage::default(),
                });
            entry.invocations += 1;
            entry.usage.add_assign(&inv.usage);
        }

        Self {
            invocations,
            by_agent,
            total,
        }
    }

    /// Serializes this report as pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("failed to serialize swarm token usage report")
    }

    /// Writes this report as pretty-printed JSON (with a trailing newline) to `path`,
    /// creating parent directories as needed.
    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create token report directory '{}'",
                        parent.display()
                    )
                })?;
            }
        }
        let mut json = self.to_json_pretty()?;
        json.push('\n');
        fs::write(path, json.as_bytes()).with_context(|| {
            format!(
                "failed to write swarm token usage report to '{}'",
                path.display()
            )
        })
    }
}

/// Thread-safe accumulator of per-invocation token usage across a running `ai swarm`.
#[derive(Debug, Default)]
pub struct TokenUsageTracker {
    invocations: Mutex<Vec<AgentInvocationUsage>>,
}

impl TokenUsageTracker {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a completed, failed, or stopped agent invocation.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        agent: impl Into<String>,
        role: impl Into<String>,
        command: impl Into<String>,
        iteration: usize,
        status: InvocationOutcomeStatus,
        duration_seconds: f64,
        conversation_id: Option<String>,
        usage: Option<TokenUsage>,
    ) {
        let mut guard = self
            .invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sequence = guard.len() + 1;
        let rounded_duration = (duration_seconds * 1000.0).round() / 1000.0;
        let (usage_reported, usage_val) = match usage {
            Some(u) => (true, u),
            None => (false, TokenUsage::default()),
        };
        guard.push(AgentInvocationUsage {
            sequence,
            agent: agent.into(),
            role: role.into(),
            command: command.into(),
            iteration,
            status,
            duration_seconds: rounded_duration,
            conversation_id,
            usage_reported,
            usage: usage_val,
        });
    }

    /// Builds a snapshot [`SwarmTokenReport`] of all recorded invocations so far.
    pub fn build_report(&self) -> SwarmTokenReport {
        let guard = self
            .invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        SwarmTokenReport::from_invocations(guard.clone())
    }
}
