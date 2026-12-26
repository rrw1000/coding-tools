use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4o-mini";

/// Supported external coding agents for diff insights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Agy,
    Pi,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Agy => "agy",
            AgentKind::Pi => "pi",
        }
    }
}

impl std::fmt::Display for AgentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Browser-based git diff viewer with dependency analysis, LLM summaries, and coding agent insights.
#[derive(Clone, Parser)]
#[command(name = "vdiff", version, about)]
pub struct Cli {
    /// Target git commit SHA, branch name, tag, HEAD, or range (A..B or A...B).
    pub target: String,

    /// Explicit base git ref to diff against (cannot be combined with range syntax in TARGET).
    #[arg(long)]
    pub base: Option<String>,

    /// Path to the git repository (defaults to current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Host address to bind the HTTP server to.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Port to bind the HTTP server to (0 chooses an available ephemeral port).
    #[arg(long, default_value_t = 0)]
    pub port: u16,

    /// Do not automatically open the URL in the default browser.
    #[arg(long)]
    pub no_open: bool,

    /// Coding agent to run for diff insights (agy or pi).
    #[arg(long, value_enum, env = "VDIFF_AGENT")]
    pub agent: Option<AgentKind>,

    /// Optional explicit binary path for the coding agent (CLI/env only; never exposed to HTTP).
    #[arg(long, env = "VDIFF_AGENT_BIN")]
    pub agent_bin: Option<PathBuf>,

    /// Timeout in seconds for coding agent execution.
    #[arg(long, default_value_t = 180)]
    pub agent_timeout: u64,

    /// When --agent is set, wait for manual trigger from the UI instead of running on startup.
    #[arg(long)]
    pub no_auto_agent: bool,

    /// API key for the OpenAI-compatible endpoint (used for Summary and Ask a Question).
    #[arg(long, env = "OPENAI_API_KEY")]
    pub openai_api_key: Option<String>,

    /// Base URL for the OpenAI-compatible API.
    #[arg(long, env = "OPENAI_BASE_URL", default_value = DEFAULT_OPENAI_BASE_URL)]
    pub openai_base_url: String,

    /// Model name for the OpenAI-compatible API.
    #[arg(long, env = "OPENAI_MODEL", default_value = DEFAULT_OPENAI_MODEL)]
    pub openai_model: String,
}

impl Cli {
    /// Return `agent_bin` only when set to a non-empty, non-whitespace path.
    pub fn normalized_agent_bin(&self) -> Option<PathBuf> {
        self.agent_bin
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty() && !p.to_string_lossy().trim().is_empty())
            .cloned()
    }
}

impl fmt::Debug for Cli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cli")
            .field("target", &self.target)
            .field("base", &self.base)
            .field("repo", &self.repo)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("no_open", &self.no_open)
            .field("agent", &self.agent)
            .field("agent_bin", &self.agent_bin)
            .field("agent_timeout", &self.agent_timeout)
            .field("no_auto_agent", &self.no_auto_agent)
            .field(
                "openai_api_key",
                &self
                    .openai_api_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|_| "<redacted>"),
            )
            .field("openai_base_url", &self.openai_base_url)
            .field("openai_model", &self.openai_model)
            .finish()
    }
}
