use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

/// Token usage counters reported by an agent invocation (`agy --output-format stream-json`/`json`
/// or `pi --mode json`).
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

/// Parsed output of a single agent invocation (`agy` or `pi`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgyInvocationOutput {
    /// Assistant response text extracted from `agy` `stream-json`/`json`, `pi --mode json`,
    /// or raw plain-text stdout.
    pub text: String,
    /// Token usage reported for this invocation, if any.
    pub usage: Option<TokenUsage>,
    /// Conversation or session ID emitted by the agent, if present.
    pub conversation_id: Option<String>,
    /// Duration reported by the agent, if present.
    pub duration_seconds: Option<f64>,
    /// Number of model turns reported by the agent, if present.
    pub num_turns: Option<u64>,
    /// Error message reported inside the agent's JSON stream, if present.
    pub error: Option<String>,
}

/// Alias for [`AgyInvocationOutput`] representing parsed output from any supported agent (`agy` or `pi`).
pub type AgentInvocationOutput = AgyInvocationOutput;

/// Live output event emitted while streaming an agent's stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStreamLine<'a> {
    /// Completed line of visible assistant text.
    Text(&'a str),
    /// Live non-text activity event (for example, `[tool] read_file`).
    Activity(&'a str),
}

/// Streaming parser for `agy --output-format stream-json` (and `--output-format json`),
/// `pi --mode json` JSONL event streams, and plain-text output.
///
/// Feeds assistant response lines to callers in real time as `text_delta` chunks arrive while
/// extracting `TokenUsage` from completion events (falling back to per-step / per-message usages
/// if an invocation terminates or is cancelled early).
#[derive(Debug, Default)]
pub struct AgyStreamParser {
    saw_json_protocol: bool,
    saw_pi_protocol: bool,
    saw_any_line: bool,
    emitted_any_delta: bool,
    line_buf: String,
    accumulated_text: String,
    result_response: Option<String>,
    result_usage: Option<TokenUsage>,
    step_usage: BTreeMap<u64, TokenUsage>,
    anonymous_step_usage: Vec<TokenUsage>,
    seen_tool_steps: BTreeSet<u64>,
    pi_assistant_texts: Vec<String>,
    pi_accumulated_usage: TokenUsage,
    pi_has_usage: bool,
    pi_recorded_assistant_messages: u64,
    pi_saw_assistant_msg_end_in_turn: bool,
    pi_needs_newline_before_delta: bool,
    conversation_id: Option<String>,
    duration_seconds: Option<f64>,
    num_turns: Option<u64>,
    error: Option<String>,
}

/// Alias for [`AgyStreamParser`] supporting both `agy` and `pi` JSON event streams.
pub type AgentStreamParser = AgyStreamParser;

impl AgyStreamParser {
    /// Creates a fresh streaming parser for a single `agy` invocation.
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes a single stdout line from the agent process, invoking `on_text_line` for each
    /// completed visible assistant text line.
    pub fn push_line<F>(&mut self, raw_line: &str, mut on_text_line: F)
    where
        F: FnMut(&str),
    {
        self.push_line_events(raw_line, |ev| {
            if let AgentStreamLine::Text(line) = ev {
                on_text_line(line);
            }
        });
    }

    /// Consumes a single stdout line from the agent process, invoking `on_event` for each
    /// completed visible assistant text line and each live tool execution activity event.
    pub fn push_line_events<F>(&mut self, raw_line: &str, mut on_event: F)
    where
        F: FnMut(AgentStreamLine<'_>),
    {
        self.saw_any_line = true;
        let trimmed = raw_line.trim();

        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(trimmed)
            {
                if self.try_handle_json_object(&map, &mut on_event) {
                    return;
                }
            }
        }

        if !self.saw_json_protocol || !trimmed.is_empty() {
            on_event(AgentStreamLine::Text(raw_line));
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
            } else if self.saw_pi_protocol && !self.pi_assistant_texts.is_empty() {
                let joined = self.pi_assistant_texts.join("\n");
                for line in joined.lines() {
                    on_text_line(line);
                }
            }
        }

        let usage = if let Some(u) = self.result_usage {
            Some(u)
        } else if self.pi_has_usage {
            Some(self.pi_accumulated_usage)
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
                None if !self.accumulated_text.is_empty() => self.accumulated_text,
                None if self.saw_pi_protocol && !self.pi_assistant_texts.is_empty() => {
                    self.pi_assistant_texts.join("\n")
                }
                None => self.accumulated_text,
            }
        } else {
            raw_stdout.to_string()
        };

        let num_turns = self.num_turns.or_else(|| {
            (self.saw_pi_protocol && self.pi_recorded_assistant_messages > 0)
                .then_some(self.pi_recorded_assistant_messages)
        });

        AgyInvocationOutput {
            text,
            usage,
            conversation_id: self.conversation_id,
            duration_seconds: self.duration_seconds,
            num_turns,
            error: self.error,
        }
    }

    fn try_handle_json_object<F>(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
        on_event: &mut F,
    ) -> bool
    where
        F: FnMut(AgentStreamLine<'_>),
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
                                self.push_text_delta(delta, &mut |line| {
                                    on_event(AgentStreamLine::Text(line));
                                });
                            }
                        } else if step_type == "tool" {
                            if let Some(tool_name) = step
                                .get("tool_name")
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                let should_emit = match step
                                    .get("step_index")
                                    .and_then(serde_json::Value::as_u64)
                                {
                                    Some(idx) => self.seen_tool_steps.insert(idx),
                                    None => true,
                                };
                                if should_emit {
                                    let msg = format!("[tool] {tool_name}");
                                    on_event(AgentStreamLine::Activity(&msg));
                                }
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

        // Pi `--mode json` JSONL event stream:
        // `{"type":"session"|"agent_start"|"turn_start"|"message_start"|"message_update"|"message_end"|"turn_end"|"agent_end"|...}`
        if let Some(pi_type) = map.get("type").and_then(serde_json::Value::as_str) {
            if self.try_handle_pi_event(pi_type, map, on_event) {
                return true;
            }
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

    fn try_handle_pi_event<F>(
        &mut self,
        pi_type: &str,
        map: &serde_json::Map<String, serde_json::Value>,
        on_event: &mut F,
    ) -> bool
    where
        F: FnMut(AgentStreamLine<'_>),
    {
        let recognized = match pi_type {
            "session" => {
                self.saw_pi_protocol
                    || map.contains_key("id")
                    || map.contains_key("version")
                    || map.contains_key("cwd")
            }
            "agent_start"
            | "agent_end"
            | "turn_start"
            | "turn_end"
            | "message_start"
            | "message_update"
            | "message_end"
            | "tool_execution_start"
            | "tool_execution_update"
            | "tool_execution_end"
            | "auto_compaction_start"
            | "auto_compaction_end"
            | "auto_retry_start"
            | "auto_retry_end"
            | "extension_error" => true,
            _ => false,
        };
        if !recognized {
            return false;
        }

        self.saw_json_protocol = true;
        self.saw_pi_protocol = true;

        match pi_type {
            "session" => {
                if let Some(id) = map.get("id").and_then(serde_json::Value::as_str) {
                    if self.conversation_id.is_none() && !id.is_empty() {
                        self.conversation_id = Some(id.to_string());
                    }
                }
            }
            "turn_start" => {
                self.pi_saw_assistant_msg_end_in_turn = false;
            }
            "tool_execution_start" => {
                if let Some(tool_name) = map
                    .get("toolName")
                    .or_else(|| map.get("tool_name"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let msg = format!("[tool] {tool_name}");
                    on_event(AgentStreamLine::Activity(&msg));
                }
            }
            "tool_execution_end" => {
                let is_err = map
                    .get("isError")
                    .or_else(|| map.get("is_error"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if is_err {
                    let tool_name = map
                        .get("toolName")
                        .or_else(|| map.get("tool_name"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("tool");
                    let err_detail = map
                        .get("result")
                        .and_then(|r| {
                            r.as_str().map(str::to_string).or_else(|| {
                                r.get("content")
                                    .and_then(serde_json::Value::as_array)
                                    .and_then(|items| {
                                        items.iter().find_map(|item| {
                                            item.get("text")
                                                .and_then(serde_json::Value::as_str)
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                                .map(str::to_string)
                                        })
                                    })
                            })
                        })
                        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
                        .filter(|s| !s.is_empty());
                    let msg = match err_detail {
                        Some(detail) => format!("[tool error] {tool_name}: {detail}"),
                        None => format!("[tool error] {tool_name} failed"),
                    };
                    on_event(AgentStreamLine::Activity(&msg));
                }
            }
            "message_update" => {
                if let Some(ame) = map
                    .get("assistantMessageEvent")
                    .and_then(serde_json::Value::as_object)
                {
                    let sub_type = ame
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    match sub_type {
                        "text_delta" => {
                            if let Some(delta) = ame.get("delta").and_then(serde_json::Value::as_str)
                            {
                                if self.pi_needs_newline_before_delta {
                                    self.pi_needs_newline_before_delta = false;
                                    if !delta.starts_with('\n')
                                        && !self.accumulated_text.ends_with('\n')
                                    {
                                        self.accumulated_text.push('\n');
                                    }
                                }
                                self.push_text_delta(delta, &mut |line| {
                                    on_event(AgentStreamLine::Text(line));
                                });
                            }
                        }
                        "error" => {
                            let err_msg = ame
                                .get("error")
                                .and_then(serde_json::Value::as_object)
                                .and_then(|e| {
                                    e.get("errorMessage")
                                        .or_else(|| e.get("message"))
                                        .and_then(serde_json::Value::as_str)
                                })
                                .or_else(|| ame.get("errorMessage").and_then(serde_json::Value::as_str))
                                .or_else(|| ame.get("reason").and_then(serde_json::Value::as_str));
                            if let Some(err) = err_msg {
                                if !err.trim().is_empty() {
                                    self.error = Some(err.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_end" => {
                if let Some(msg) = map.get("message").and_then(serde_json::Value::as_object) {
                    if msg.get("role").and_then(serde_json::Value::as_str) == Some("assistant") {
                        if !self.line_buf.is_empty() {
                            let trailing =
                                self.line_buf.trim_end_matches(['\r', '\n']).to_string();
                            self.line_buf.clear();
                            on_event(AgentStreamLine::Text(&trailing));
                        }
                        if !self.accumulated_text.is_empty() {
                            self.pi_needs_newline_before_delta = true;
                        }
                        self.pi_saw_assistant_msg_end_in_turn = true;
                        self.pi_recorded_assistant_messages += 1;
                        self.ingest_pi_assistant_message(msg);
                    }
                }
            }
            "turn_end" => {
                if !self.pi_saw_assistant_msg_end_in_turn {
                    if let Some(msg) = map.get("message").and_then(serde_json::Value::as_object) {
                        if msg.get("role").and_then(serde_json::Value::as_str) == Some("assistant") {
                            self.pi_recorded_assistant_messages += 1;
                            self.ingest_pi_assistant_message(msg);
                        }
                    }
                }
                self.pi_saw_assistant_msg_end_in_turn = false;
            }
            "agent_end" => {
                if let Some(msgs) = map.get("messages").and_then(serde_json::Value::as_array) {
                    if self.pi_recorded_assistant_messages == 0 {
                        for m in msgs {
                            if let Some(obj) = m.as_object() {
                                if obj.get("role").and_then(serde_json::Value::as_str)
                                    == Some("assistant")
                                {
                                    self.pi_recorded_assistant_messages += 1;
                                    self.ingest_pi_assistant_message(obj);
                                }
                            }
                        }
                    } else if self.error.is_none() {
                        for m in msgs.iter().rev() {
                            if let Some(obj) = m.as_object() {
                                if obj.get("role").and_then(serde_json::Value::as_str)
                                    == Some("assistant")
                                {
                                    self.extract_pi_error(obj);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            "extension_error" if self.error.is_none() => {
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

        true
    }

    fn ingest_pi_assistant_message(
        &mut self,
        msg: &serde_json::Map<String, serde_json::Value>,
    ) {
        if let Some(usage_val) = msg.get("usage") {
            if let Some(usage) = parse_pi_usage_value(usage_val) {
                self.pi_accumulated_usage.add_assign(&usage);
                self.pi_has_usage = true;
            }
        }
        let text = extract_pi_message_text(msg);
        if !text.is_empty() {
            self.pi_assistant_texts.push(text);
        }
        self.extract_pi_error(msg);
    }

    fn extract_pi_error(&mut self, msg: &serde_json::Map<String, serde_json::Value>) {
        if let Some(err) = msg
            .get("errorMessage")
            .and_then(serde_json::Value::as_str)
            .or_else(|| msg.get("error").and_then(serde_json::Value::as_str))
        {
            if !err.trim().is_empty() {
                self.error = Some(err.to_string());
                return;
            }
        }
        if msg.get("stopReason").and_then(serde_json::Value::as_str) == Some("error")
            && self.error.is_none()
        {
            self.error = Some("pi stopped with stopReason=error".to_string());
        }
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

fn parse_pi_usage_value(val: &serde_json::Value) -> Option<TokenUsage> {
    let obj = val.as_object()?;
    let has_any = obj.contains_key("input")
        || obj.contains_key("input_tokens")
        || obj.contains_key("inputTokens")
        || obj.contains_key("output")
        || obj.contains_key("output_tokens")
        || obj.contains_key("outputTokens")
        || obj.contains_key("totalTokens")
        || obj.contains_key("total_tokens")
        || obj.contains_key("cacheRead")
        || obj.contains_key("cache_read")
        || obj.contains_key("reasoning");
    if !has_any {
        return None;
    }

    let input = obj
        .get("input")
        .or_else(|| obj.get("input_tokens"))
        .or_else(|| obj.get("inputTokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let output = obj
        .get("output")
        .or_else(|| obj.get("output_tokens"))
        .or_else(|| obj.get("outputTokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let thinking = obj
        .get("reasoning")
        .or_else(|| obj.get("thinking"))
        .or_else(|| obj.get("thinking_tokens"))
        .or_else(|| obj.get("reasoningTokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let cache_read = obj
        .get("cacheRead")
        .or_else(|| obj.get("cache_read"))
        .or_else(|| obj.get("cache_read_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let cache_write = obj
        .get("cacheWrite")
        .or_else(|| obj.get("cache_write"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let mut total = obj
        .get("totalTokens")
        .or_else(|| obj.get("total_tokens"))
        .or_else(|| obj.get("total"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);

    if total == 0 && (input > 0 || output > 0 || cache_read > 0 || cache_write > 0) {
        total = input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write);
    }

    Some(TokenUsage {
        input_tokens: input,
        output_tokens: output,
        thinking_tokens: thinking,
        cache_read_tokens: cache_read,
        total_tokens: total,
    })
}

fn extract_pi_message_text(msg: &serde_json::Map<String, serde_json::Value>) -> String {
    match msg.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(blocks)) => {
            let mut out = String::new();
            for block in blocks {
                if let Some(obj) = block.as_object() {
                    if obj.get("type").and_then(serde_json::Value::as_str) == Some("text") {
                        if let Some(text) = obj.get("text").and_then(serde_json::Value::as_str) {
                            out.push_str(text);
                        }
                    }
                }
            }
            out
        }
        _ => String::new(),
    }
}

/// Convenience helper for parsing complete `agy` or `pi` stdout without live streaming callbacks.
pub fn parse_agy_output(raw_stdout: &str) -> AgyInvocationOutput {
    AgyStreamParser::new().finish(raw_stdout, |_| {})
}

/// Convenience alias for [`parse_agy_output`] supporting both `agy` and `pi` stdout formats.
pub fn parse_agent_output(raw_stdout: &str) -> AgentInvocationOutput {
    parse_agy_output(raw_stdout)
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
