use crate::agent::find_path_with_boundary;
use crate::cli::{DEFAULT_OPENAI_BASE_URL, DEFAULT_OPENAI_MODEL};
use crate::deps::{format_dependency_outline, DependencyAnalysis};
use crate::diff::{FileDiff, LineKind};
use crate::git::LoadedDiff;
use crate::tree::format_tree_outline;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use reqwest::{redirect, Client, Url};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::time::Duration;

/// Default OpenAI-compatible base URL for a local llama server.
pub const DEFAULT_LOCAL_LLAMA_BASE_URL: &str = "http://127.0.0.1:9931/v1";
/// Default port to probe for a local llama server when `OPENAI_API_KEY` is absent.
pub const DEFAULT_LOCAL_LLAMA_PORT: u16 = 9931;
/// Default model name when falling back to a local llama server.
pub const DEFAULT_LOCAL_LLAMA_MODEL: &str = "default";

/// Probe whether a local llama server is reachable on `port` (checks `127.0.0.1` then `::1`).
pub async fn probe_local_llama_server(port: u16, timeout: Duration) -> Option<String> {
    let candidates = [
        (
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            format!("http://127.0.0.1:{port}/v1"),
        ),
        (
            std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
            format!("http://[::1]:{port}/v1"),
        ),
    ];
    for (addr, base_url) in candidates {
        if let Ok(Ok(_stream)) =
            tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await
        {
            return Some(base_url);
        }
    }
    None
}

/// Resolve the effective OpenAI configuration, falling back to a detected local llama server
/// (using model `"default"` unless overridden) when no API key and no custom base URL are set.
pub fn resolve_openai_config(
    api_key: Option<String>,
    base_url: String,
    model: String,
    local_llama_url: Option<String>,
) -> OpenAiConfig {
    let mut config = OpenAiConfig {
        api_key,
        base_url,
        model,
    };
    if !config.is_configured() {
        if let Some(llama_url) = local_llama_url {
            config.base_url = llama_url;
            if config.model.trim().is_empty() || config.model == DEFAULT_OPENAI_MODEL {
                config.model = DEFAULT_LOCAL_LLAMA_MODEL.to_string();
            }
        }
    }
    config
}

const MAX_SUMMARY_DIFF_CHARS: usize = 55_000;
const MAX_ASK_DIFF_CHARS: usize = 45_000;
const MAX_OPENAI_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Validate `--openai-base-url` (must be http/https, no userinfo, no query string, no fragment).
pub fn validate_openai_base_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("OpenAI base URL must not be empty");
    }
    let url = Url::parse(trimmed)
        .with_context(|| format!("invalid OpenAI base URL '{trimmed}'"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => bail!("unsupported OpenAI base URL scheme '{other}' (only http and https are allowed)"),
    }
    if url.host().is_none() {
        bail!("OpenAI base URL must include a valid host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("OpenAI base URL must not contain embedded userinfo credentials");
    }
    if url.query().is_some() {
        bail!("OpenAI base URL must not contain a query string");
    }
    if url.fragment().is_some() {
        bail!("OpenAI base URL must not contain a URL fragment");
    }
    Ok(url)
}

fn is_loopback_url_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Configuration for the OpenAI-compatible chat completions API.
#[derive(Clone)]
pub struct OpenAiConfig {
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiConfig")
            .field(
                "api_key",
                &self
                    .api_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|_| "<redacted>"),
            )
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish()
    }
}

impl OpenAiConfig {
    /// Returns true if a non-empty API key is provided OR a custom base URL is configured
    /// (supporting local OpenAI-compatible servers such as llama.cpp, Ollama, or vLLM).
    pub fn is_configured(&self) -> bool {
        self.has_api_key() || self.is_custom_base_url()
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_deref()
            .map(|k| !k.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn is_custom_base_url(&self) -> bool {
        let normalized = self.base_url.trim().trim_end_matches('/');
        !normalized.is_empty() && normalized != DEFAULT_OPENAI_BASE_URL
    }

    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim().trim_end_matches('/'))
    }
}

/// Reference to a changed file (and optional line number) in the diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    pub path: String,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub label: Option<String>,
}

/// Hierarchical item inside a Functionality or Implementation Strategy group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryItem {
    pub title: String,
    pub detail: String,
    #[serde(default)]
    pub links: Vec<FileRef>,
    #[serde(default)]
    pub children: Vec<SummaryItem>,
}

/// Top-level group inside Functionality or Implementation Strategy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryGroup {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub links: Vec<FileRef>,
    #[serde(default)]
    pub items: Vec<SummaryItem>,
}

/// Complete LLM-generated hierarchical diff summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HierarchicalSummary {
    pub overview: String,
    pub functionality: Vec<SummaryGroup>,
    pub implementation_strategy: Vec<SummaryGroup>,
    pub model: String,
    pub generated_at: String,
    #[serde(default)]
    pub raw_fallback: Option<String>,
}

/// Public HTTP state for `/api/summary`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryStatus {
    NotConfigured,
    Idle,
    Loading,
    Ready,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryState {
    pub status: SummaryStatus,
    pub model: String,
    pub error: Option<String>,
    pub summary: Option<HierarchicalSummary>,
}

impl SummaryState {
    pub fn initial(config: &OpenAiConfig) -> Self {
        Self {
            status: if config.is_configured() {
                SummaryStatus::Idle
            } else {
                SummaryStatus::NotConfigured
            },
            model: config.model.clone(),
            error: None,
            summary: None,
        }
    }
}

/// A single turn in the Ask a Question conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

/// Request body for `POST /api/ask`.
#[derive(Debug, Clone, Deserialize)]
pub struct AskRequest {
    pub question: String,
    #[serde(default)]
    pub history: Vec<ChatTurn>,
    #[serde(default)]
    pub focus_file: Option<String>,
}

/// Response body for `POST /api/ask`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResponse {
    pub answer: String,
    pub references: Vec<FileRef>,
    pub model: String,
}

/// HTTP client wrapper for calling OpenAI-compatible chat completions endpoints.
#[derive(Clone)]
pub struct OpenAiClient {
    config: OpenAiConfig,
    http: Client,
}

impl OpenAiClient {
    pub fn new(config: OpenAiConfig) -> Result<Self> {
        let parsed_url = validate_openai_base_url(&config.base_url)?;
        if parsed_url.scheme() == "http" && config.has_api_key() && !is_loopback_url_host(&parsed_url) {
            eprintln!(
                "vdiff warning: sending OPENAI_API_KEY over unencrypted non-loopback HTTP ({})",
                config.base_url.trim()
            );
        }

        let http = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .context("failed to initialize HTTP client")?;
        Ok(Self { config, http })
    }

    pub fn config(&self) -> &OpenAiConfig {
        &self.config
    }

    /// Scrub the configured API key from any string returned to callers or UI.
    pub fn scrub_secret(&self, text: &str) -> String {
        if let Some(key) = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            text.replace(key, "<redacted>")
        } else {
            text.to_string()
        }
    }

    /// Generate a structured hierarchical diff summary with "Functionality" and "Implementation Strategy" sections.
    pub async fn generate_summary(
        &self,
        diff: &LoadedDiff,
        deps: &DependencyAnalysis,
    ) -> Result<HierarchicalSummary> {
        if !self.config.is_configured() {
            bail!(
                "OpenAI-compatible API is not configured. Set OPENAI_API_KEY (or configure a custom OPENAI_BASE_URL for local models)."
            );
        }

        let system_prompt = "You are a senior software engineer producing a clear, hierarchical technical summary of a git diff.\n\
            Return ONLY a valid JSON object matching this exact structure:\n\
            {\n  \
              \"overview\": \"Concise 2-4 sentence executive summary of the entire change\",\n  \
              \"functionality\": [\n    \
                {\n      \
                  \"title\": \"High-level functional area\",\n      \
                  \"summary\": \"What user-facing or behavioral capability changed\",\n      \
                  \"links\": [{\"path\": \"exact/changed/path\", \"line\": 12, \"label\": \"short note\"}],\n      \
                  \"items\": [\n        \
                    {\n          \
                      \"title\": \"Specific behavioral change\",\n          \
                      \"detail\": \"Clear explanation\",\n          \
                      \"links\": [{\"path\": \"exact/changed/path\", \"line\": 42, \"label\": \"optional\"}],\n          \
                      \"children\": []\n        \
                    }\n      \
                  ]\n    \
                }\n  \
              ],\n  \
              \"implementation_strategy\": [\n    \
                {\n      \
                  \"title\": \"Architectural or technical pillar\",\n      \
                  \"summary\": \"How the solution is designed and structured\",\n      \
                  \"links\": [{\"path\": \"exact/changed/path\", \"line\": null, \"label\": \"optional\"}],\n      \
                  \"items\": [\n        \
                    {\n          \
                      \"title\": \"Design decision, data flow, or pattern\",\n          \
                      \"detail\": \"Why it was implemented this way and how pieces connect\",\n          \
                      \"links\": [{\"path\": \"exact/changed/path\", \"line\": 18, \"label\": \"optional\"}],\n          \
                      \"children\": []\n        \
                    }\n      \
                  ]\n    \
                }\n  \
              ]\n\
            }\n\
            Rules:\n\
            - Both `functionality` and `implementation_strategy` MUST be non-empty arrays.\n\
            - Every `links[].path` MUST exactly match one of the changed file paths in the diff.\n\
            - Use nested `children` inside `items` when breaking complex changes into sub-steps.";

        let user_prompt = build_summary_context(diff, deps);

        let messages = vec![
            ApiMessage {
                role: "system".to_string(),
                content: system_prompt.to_string(),
            },
            ApiMessage {
                role: "user".to_string(),
                content: user_prompt,
            },
        ];

        let raw = self.chat_completion(&messages, Some(0.2)).await?;
        let valid_files: HashSet<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
        Ok(parse_hierarchical_summary(&raw, &self.config.model, &valid_files))
    }

    /// Answer a user question about the diff using context-budgeted prompt and conversation history.
    pub async fn ask_question(
        &self,
        diff: &LoadedDiff,
        deps: &DependencyAnalysis,
        req: &AskRequest,
    ) -> Result<AskResponse> {
        if !self.config.is_configured() {
            bail!(
                "OpenAI-compatible API is not configured. Set OPENAI_API_KEY (or configure a custom OPENAI_BASE_URL for local models)."
            );
        }

        let question = req.question.trim();
        if question.is_empty() {
            bail!("question must not be empty");
        }

        let system_prompt = "You are a helpful code review assistant answering questions about a specific git diff.\n\
            Base your answers strictly on the provided diff context, commit metadata, directory tree, and dependency sections.\n\
            Whenever you reference a changed file, include its exact repository path (optionally with `:line`, e.g. `src/server.rs:42`) so the UI can link directly to it.\n\
            Be concise, accurate, and explicit if something is outside the provided diff context.";

        let context_block = build_ask_context(diff, deps, question, req.focus_file.as_deref());

        let mut messages = vec![
            ApiMessage {
                role: "system".to_string(),
                content: system_prompt.to_string(),
            },
            ApiMessage {
                role: "user".to_string(),
                content: format!("Here is the git diff context for our conversation:\n\n{context_block}"),
            },
            ApiMessage {
                role: "assistant".to_string(),
                content: "Understood. I have reviewed the diff context and am ready to answer your questions with file references.".to_string(),
            },
        ];

        // Include up to last 8 turns of sanitized conversation history
        let history_start = req.history.len().saturating_sub(8);
        for turn in &req.history[history_start..] {
            let role = match turn.role.as_str() {
                "user" => "user",
                "assistant" => "assistant",
                _ => continue,
            };
            let trimmed = turn.content.trim();
            if !trimmed.is_empty() {
                messages.push(ApiMessage {
                    role: role.to_string(),
                    content: trimmed.chars().take(4000).collect(),
                });
            }
        }

        let mut final_q = question.to_string();
        if let Some(focus) = req.focus_file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            final_q = format!("[Focused file: {focus}]\n{question}");
        }
        messages.push(ApiMessage {
            role: "user".to_string(),
            content: final_q,
        });

        let answer = self.chat_completion(&messages, Some(0.3)).await?;
        let valid_files: HashSet<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
        let references = extract_referenced_files(&answer, &valid_files, req.focus_file.as_deref());

        Ok(AskResponse {
            answer,
            references,
            model: self.config.model.clone(),
        })
    }

    async fn chat_completion(
        &self,
        messages: &[ApiMessage],
        temperature: Option<f32>,
    ) -> Result<String> {
        let url = self.config.chat_completions_url();
        let body = ChatCompletionRequest {
            model: self.config.model.clone(),
            messages: messages.to_vec(),
            temperature,
        };

        let mut req = self.http.post(&url).json(&body);
        if let Some(key) = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            req = req.bearer_auth(key);
        }

        let mut resp = req.send().await.map_err(|err| {
            anyhow!(
                "failed to contact OpenAI-compatible endpoint '{}': {}",
                self.scrub_secret(&url),
                self.scrub_secret(&err.to_string())
            )
        })?;

        let status = resp.status();
        if let Some(len) = resp.content_length() {
            if len > MAX_OPENAI_RESPONSE_BYTES as u64 {
                bail!(
                    "OpenAI-compatible API response exceeded maximum size of {} bytes",
                    MAX_OPENAI_RESPONSE_BYTES
                );
            }
        }

        let mut body_bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            anyhow!(
                "failed to read response body from OpenAI-compatible API: {}",
                self.scrub_secret(&err.to_string())
            )
        })? {
            if body_bytes.len().saturating_add(chunk.len()) > MAX_OPENAI_RESPONSE_BYTES {
                bail!(
                    "OpenAI-compatible API response exceeded maximum size of {} bytes",
                    MAX_OPENAI_RESPONSE_BYTES
                );
            }
            body_bytes.extend_from_slice(&chunk);
        }
        let resp_text = String::from_utf8_lossy(&body_bytes).into_owned();

        if !status.is_success() {
            // Extract structured error message cleanly and scrub any accidental secret echo
            let err_msg = serde_json::from_str::<serde_json::Value>(&resp_text)
                .ok()
                .and_then(|v| {
                    v.get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| resp_text.chars().take(400).collect());
            bail!(
                "OpenAI-compatible API returned HTTP {}: {}",
                status.as_u16(),
                self.scrub_secret(&err_msg)
            );
        }

        let parsed: ChatCompletionResponse = serde_json::from_str(&resp_text).map_err(|err| {
            anyhow!(
                "failed to decode JSON response from OpenAI-compatible API: {}",
                self.scrub_secret(&err.to_string())
            )
        })?;

        let content = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .ok_or_else(|| anyhow!("OpenAI-compatible API returned an empty completion"))?;

        Ok(content)
    }
}

#[derive(Debug, Clone, Serialize)]
struct ApiMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatCompletionChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChoice {
    message: ChatCompletionMessage,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionMessage {
    content: Option<String>,
}

fn build_summary_context(diff: &LoadedDiff, deps: &DependencyAnalysis) -> String {
    let mut ctx = String::new();
    ctx.push_str(&format!(
        "Repository: {}\nTarget: {} ({}..{})\nHead commit: {} - {}\nStats: {} files changed, +{} additions, -{} deletions\n\n",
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

    if !diff.metadata.commits.is_empty() {
        ctx.push_str("Commits:\n");
        for c in diff.metadata.commits.iter().take(25) {
            ctx.push_str(&format!("- {} {} (by {})\n", c.short_sha, c.subject, c.author_name));
        }
        ctx.push('\n');
    }

    ctx.push_str("Directory tree of changed files:\n");
    ctx.push_str(&format_tree_outline(&diff.tree));
    ctx.push('\n');

    ctx.push_str(&format_dependency_outline(deps));
    ctx.push('\n');

    ctx.push_str("Detailed file diffs:\n");
    let mut used = 0usize;
    for file in &diff.files {
        let block = render_file_diff_compact(file);
        if used + block.len() > MAX_SUMMARY_DIFF_CHARS {
            let remaining = MAX_SUMMARY_DIFF_CHARS.saturating_sub(used);
            if remaining > 300 {
                let mut end = remaining;
                while end > 0 && !block.is_char_boundary(end) {
                    end -= 1;
                }
                ctx.push_str(&block[..end]);
                ctx.push_str("\n[...truncated for context budget...]\n");
            } else {
                ctx.push_str(&format!(
                    "\n=== {} [{} +{} -{}] (omitted due to context budget) ===\n",
                    file.path,
                    file.status.as_str(),
                    file.additions,
                    file.deletions
                ));
            }
            used = MAX_SUMMARY_DIFF_CHARS;
        } else {
            ctx.push_str(&block);
            used += block.len();
        }
    }

    ctx
}

fn build_ask_context(
    diff: &LoadedDiff,
    deps: &DependencyAnalysis,
    question: &str,
    focus_file: Option<&str>,
) -> String {
    let mut ctx = String::new();
    ctx.push_str(&format!(
        "Repository: {}\nTarget: {} ({}..{})\nHead commit: {} - {}\nStats: {} files changed (+{} -{})\n\n",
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

    ctx.push_str("Changed files tree:\n");
    ctx.push_str(&format_tree_outline(&diff.tree));
    ctx.push('\n');

    ctx.push_str(&format_dependency_outline(deps));
    ctx.push('\n');

    // Rank files so focused file and files mentioned in the question come first
    let q_lower = question.to_ascii_lowercase();
    let mut ranked: Vec<(i32, &FileDiff)> = diff
        .files
        .iter()
        .map(|f| {
            let mut score = 0i32;
            if focus_file.map(|ff| ff == f.path).unwrap_or(false) {
                score += 1000;
            }
            let path_lower = f.path.to_ascii_lowercase();
            let base_lower = path_lower.rsplit('/').next().unwrap_or(&path_lower);
            if q_lower.contains(&path_lower) {
                score += 500;
            } else if q_lower.contains(base_lower) {
                score += 250;
            }
            (score, f)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.index.cmp(&b.1.index)));

    ctx.push_str("Relevant diff excerpts:\n");
    let mut used = 0usize;
    for (_, file) in ranked {
        let block = render_file_diff_compact(file);
        if used + block.len() > MAX_ASK_DIFF_CHARS {
            let remaining = MAX_ASK_DIFF_CHARS.saturating_sub(used);
            if remaining > 400 {
                let mut end = remaining;
                while end > 0 && !block.is_char_boundary(end) {
                    end -= 1;
                }
                ctx.push_str(&block[..end]);
                ctx.push_str("\n[...truncated...]\n");
                used = MAX_ASK_DIFF_CHARS;
            }
            continue;
        }
        ctx.push_str(&block);
        used += block.len();
    }

    ctx
}

fn render_file_diff_compact(file: &FileDiff) -> String {
    let mut out = format!(
        "\n=== {} [{} +{} -{}] ===\n",
        file.path,
        file.status.as_str(),
        file.additions,
        file.deletions
    );
    if file.is_binary {
        out.push_str("(binary file)\n");
        return out;
    }
    for hunk in &file.hunks {
        out.push_str(&hunk.header);
        out.push('\n');
        for line in &hunk.lines {
            let prefix = match line.kind {
                LineKind::Added => '+',
                LineKind::Deleted => '-',
                LineKind::Context => ' ',
                LineKind::NoNewline => '\\',
            };
            if let Some(ln) = line.new_line.or(line.old_line) {
                out.push_str(&format!("{ln}:{prefix}{}\n", line.content));
            } else {
                out.push_str(&format!("{prefix}{}\n", line.content));
            }
        }
    }
    out
}

#[derive(Deserialize)]
struct RawSummaryPayload {
    #[serde(default)]
    overview: String,
    #[serde(default)]
    functionality: Vec<SummaryGroup>,
    #[serde(default)]
    implementation_strategy: Vec<SummaryGroup>,
}

/// Parse an LLM response into a validated `HierarchicalSummary`, with graceful markdown fallback.
pub fn parse_hierarchical_summary(
    raw: &str,
    model: &str,
    valid_files: &HashSet<&str>,
) -> HierarchicalSummary {
    let trimmed = raw.trim();
    let generated_at = Utc::now().to_rfc3339();

    if let Some(mut payload) = try_parse_summary_json(trimmed) {
        for group in &mut payload.functionality {
            sanitize_group(group, valid_files);
        }
        for group in &mut payload.implementation_strategy {
            sanitize_group(group, valid_files);
        }
        return HierarchicalSummary {
            overview: if payload.overview.trim().is_empty() {
                "Summary generated for the diff.".to_string()
            } else {
                payload.overview.trim().to_string()
            },
            functionality: payload.functionality,
            implementation_strategy: payload.implementation_strategy,
            model: model.to_string(),
            generated_at,
            raw_fallback: None,
        };
    }

    // Markdown fallback: split into Functionality and Implementation Strategy if headings exist
    if let Some((overview, functionality, implementation_strategy)) =
        parse_markdown_summary_sections(trimmed, valid_files)
    {
        return HierarchicalSummary {
            overview,
            functionality,
            implementation_strategy,
            model: model.to_string(),
            generated_at,
            raw_fallback: Some(trimmed.to_string()),
        };
    }

    let refs = extract_referenced_files(trimmed, valid_files, None);
    let overview = trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or("Hierarchical summary generated from unstructured model output.")
        .to_string();

    HierarchicalSummary {
        overview,
        functionality: vec![SummaryGroup {
            title: "Functional Changes".to_string(),
            summary: "Extracted from model response.".to_string(),
            links: refs.clone(),
            items: vec![SummaryItem {
                title: "Summary Details".to_string(),
                detail: trimmed.to_string(),
                links: refs.clone(),
                children: Vec::new(),
            }],
        }],
        implementation_strategy: vec![SummaryGroup {
            title: "Implementation Details".to_string(),
            summary: "Review linked files for implementation structure.".to_string(),
            links: refs,
            items: Vec::new(),
        }],
        model: model.to_string(),
        generated_at,
        raw_fallback: Some(trimmed.to_string()),
    }
}

fn parse_markdown_summary_sections(
    text: &str,
    valid_files: &HashSet<&str>,
) -> Option<(String, Vec<SummaryGroup>, Vec<SummaryGroup>)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ActiveSection {
        Preamble,
        Functionality,
        ImplementationStrategy,
    }

    let mut active = ActiveSection::Preamble;
    let mut saw_func_heading = false;
    let mut saw_impl_heading = false;
    let mut preamble_lines: Vec<String> = Vec::new();
    let mut func_lines: Vec<String> = Vec::new();
    let mut impl_lines: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        let heading = trimmed
            .strip_prefix("#### ")
            .or_else(|| trimmed.strip_prefix("### "))
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "));

        if let Some(h) = heading {
            let lower = h.trim().to_ascii_lowercase();
            if lower.contains("functionality") || lower.contains("functional") {
                active = ActiveSection::Functionality;
                saw_func_heading = true;
                continue;
            }
            if lower.contains("implementation") || lower.contains("strategy") {
                active = ActiveSection::ImplementationStrategy;
                saw_impl_heading = true;
                continue;
            }
        }

        match active {
            ActiveSection::Preamble => preamble_lines.push(raw_line.to_string()),
            ActiveSection::Functionality => func_lines.push(raw_line.to_string()),
            ActiveSection::ImplementationStrategy => impl_lines.push(raw_line.to_string()),
        }
    }

    if !saw_func_heading && !saw_impl_heading {
        return None;
    }

    let build_groups = |lines: &[String], default_title: &str| -> Vec<SummaryGroup> {
        let body = lines.join("\n").trim().to_string();
        if body.is_empty() {
            return Vec::new();
        }
        let mut items = Vec::new();
        let mut sub_title: Option<String> = None;
        let mut sub_buf: Vec<String> = Vec::new();

        let flush_sub = |title: &mut Option<String>, buf: &mut Vec<String>, out: &mut Vec<SummaryItem>| {
            if let Some(t) = title.take() {
                let detail = buf.join("\n").trim().to_string();
                buf.clear();
                let links = extract_referenced_files(&format!("{t}\n{detail}"), valid_files, None);
                out.push(SummaryItem {
                    title: t,
                    detail,
                    links,
                    children: Vec::new(),
                });
            }
        };

        for line in lines {
            let t = line.trim();
            if let Some(h) = t
                .strip_prefix("#### ")
                .or_else(|| t.strip_prefix("### "))
                .or_else(|| t.strip_prefix("## "))
            {
                flush_sub(&mut sub_title, &mut sub_buf, &mut items);
                sub_title = Some(h.trim().to_string());
            } else if sub_title.is_none() && (t.starts_with("- ") || t.starts_with("* ")) {
                let bullet = t[2..].trim();
                if !bullet.is_empty() {
                    let links = extract_referenced_files(bullet, valid_files, None);
                    let item_title: String = bullet.chars().take(80).collect();
                    items.push(SummaryItem {
                        title: item_title,
                        detail: bullet.to_string(),
                        links,
                        children: Vec::new(),
                    });
                }
            } else if sub_title.is_some() {
                sub_buf.push(line.clone());
            }
        }
        flush_sub(&mut sub_title, &mut sub_buf, &mut items);

        let section_links = extract_referenced_files(&body, valid_files, None);
        if items.is_empty() {
            items.push(SummaryItem {
                title: default_title.to_string(),
                detail: body.clone(),
                links: section_links.clone(),
                children: Vec::new(),
            });
        }
        let summary_line = lines
            .iter()
            .map(|l| l.trim())
            .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('-') && !l.starts_with('*'))
            .unwrap_or(default_title)
            .to_string();

        vec![SummaryGroup {
            title: default_title.to_string(),
            summary: summary_line,
            links: section_links,
            items,
        }]
    };

    let all_refs = extract_referenced_files(text, valid_files, None);
    let mut functionality = build_groups(&func_lines, "Functionality");
    if functionality.is_empty() {
        functionality.push(SummaryGroup {
            title: "Functionality".to_string(),
            summary: "See linked files for functional changes.".to_string(),
            links: all_refs.clone(),
            items: Vec::new(),
        });
    }

    let mut implementation_strategy = build_groups(&impl_lines, "Implementation Strategy");
    if implementation_strategy.is_empty() {
        implementation_strategy.push(SummaryGroup {
            title: "Implementation Strategy".to_string(),
            summary: "See linked files for implementation details.".to_string(),
            links: all_refs,
            items: Vec::new(),
        });
    }

    let overview = preamble_lines
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .or_else(|| {
            text.lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('#'))
        })
        .unwrap_or("Hierarchical summary extracted from model markdown output.")
        .to_string();

    Some((overview, functionality, implementation_strategy))
}

fn try_parse_summary_json(text: &str) -> Option<RawSummaryPayload> {
    if let Ok(p) = serde_json::from_str::<RawSummaryPayload>(text) {
        if !p.functionality.is_empty() || !p.implementation_strategy.is_empty() {
            return Some(p);
        }
    }
    for marker in ["```json", "```JSON", "```"] {
        if let Some(start) = text.find(marker) {
            let after = &text[start + marker.len()..];
            let body = after
                .strip_prefix('\n')
                .or_else(|| after.strip_prefix("\r\n"))
                .unwrap_or(after);
            if let Some(end) = body.find("```") {
                if let Ok(p) = serde_json::from_str::<RawSummaryPayload>(body[..end].trim()) {
                    if !p.functionality.is_empty() || !p.implementation_strategy.is_empty() {
                        return Some(p);
                    }
                }
            }
        }
    }
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end > start {
            if let Ok(p) = serde_json::from_str::<RawSummaryPayload>(&text[start..=end]) {
                if !p.functionality.is_empty() || !p.implementation_strategy.is_empty() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn sanitize_group(group: &mut SummaryGroup, valid_files: &HashSet<&str>) {
    group.links = sanitize_links(&group.links, valid_files);
    if group.links.is_empty() {
        let inferred = extract_referenced_files(&format!("{} {}", group.title, group.summary), valid_files, None);
        group.links = inferred;
    }
    for item in &mut group.items {
        sanitize_item(item, valid_files);
    }
}

fn sanitize_item(item: &mut SummaryItem, valid_files: &HashSet<&str>) {
    item.links = sanitize_links(&item.links, valid_files);
    if item.links.is_empty() {
        item.links = extract_referenced_files(&format!("{} {}", item.title, item.detail), valid_files, None);
    }
    for child in &mut item.children {
        sanitize_item(child, valid_files);
    }
}

fn sanitize_links(links: &[FileRef], valid_files: &HashSet<&str>) -> Vec<FileRef> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for link in links {
        let cleaned = link
            .path
            .trim()
            .trim_matches('`')
            .trim_start_matches("./")
            .trim_start_matches("a/")
            .trim_start_matches("b/");
        let (path_only, parsed_line) = if let Some((p, l)) = cleaned.rsplit_once(':') {
            if valid_files.contains(p) {
                (p, l.parse::<usize>().ok().filter(|&n| n > 0))
            } else {
                (cleaned, None)
            }
        } else {
            (cleaned, None)
        };

        if valid_files.contains(path_only) {
            let line = link.line.filter(|&n| n > 0).or(parsed_line);
            let key = (path_only.to_string(), line);
            if seen.insert(key) {
                out.push(FileRef {
                    path: path_only.to_string(),
                    line,
                    label: link.label.clone().filter(|s| !s.trim().is_empty()),
                });
            }
        }
    }
    out
}

/// Extract valid changed-file references (with optional `:line`) mentioned in a text response.
pub fn extract_referenced_files(
    text: &str,
    valid_files: &HashSet<&str>,
    focus_file: Option<&str>,
) -> Vec<FileRef> {
    let mut sorted_paths: Vec<&str> = valid_files.iter().copied().collect();
    sorted_paths.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut found = Vec::new();
    let mut seen: BTreeSet<(String, Option<usize>)> = BTreeSet::new();

    'outer: for path in &sorted_paths {
        if path.is_empty() {
            continue;
        }
        let mut search = text;
        while let Some(pos) = find_path_with_boundary(search, path) {
            let after = &search[pos + path.len()..];
            let line = after
                .strip_prefix(':')
                .and_then(|rest| {
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    digits.parse::<usize>().ok()
                })
                .filter(|&n| n > 0);
            let key = ((*path).to_string(), line);
            if seen.insert(key) {
                found.push(FileRef {
                    path: (*path).to_string(),
                    line,
                    label: None,
                });
            }
            search = after;
            // Cap total extracted references across all paths
            if found.len() >= 20 {
                break 'outer;
            }
        }
    }

    // If focus_file was set and valid but no explicit file path was mentioned, still include it
    if found.is_empty() {
        if let Some(focus) = focus_file {
            if valid_files.contains(focus) {
                found.push(FileRef {
                    path: focus.to_string(),
                    line: None,
                    label: Some("focused file".to_string()),
                });
            }
        }
    }

    found
}
