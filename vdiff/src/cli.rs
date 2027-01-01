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

const SHORT_AFTER_HELP: &str = "\
Examples:
  vdiff NOW                               Diff uncommitted working-tree changes against HEAD
  vdiff HEAD                              Diff HEAD against its parent commit
  vdiff feature/my-branch                 Diff branch against merge-base with main/master
  vdiff main..feature/my-branch           Diff explicit two-dot range
  vdiff main...feature/my-branch          Diff three-dot range (merge-base to tip)
  vdiff feature/my-branch --base main     Diff against an explicit base ref
  vdiff HEAD --repo /path/to/repo         Diff a repository other than the current directory
  cargo run -- --repo /path/to/repo HEAD  Run via Cargo (put vdiff flags and <TARGET> after `--`)

Run `vdiff --help` for full target resolution rules and all options.";

const LONG_AFTER_HELP: &str = "\
Target resolution:
  vdiff accepts exactly ONE positional argument: <TARGET>.
  - `NOW`: diffs current uncommitted working-tree changes (staged, unstaged, and untracked) against HEAD (or `--base <REF>`).
  - Single commit / tag / HEAD: diffs against its parent (or empty tree for root commits).
  - Branch name (local or remote): diffs from merge-base(<default-branch>, <TARGET>) to <TARGET>.
  - Two-dot range `A..B`: diffs directly from A to B.
  - Three-dot range `A...B`: diffs from merge-base(A, B) to B.

Common mistakes:
  - Do not pass two refs positionally (e.g. `vdiff main feature`).
    Use `vdiff main..feature`, `vdiff main...feature`, or `vdiff feature --base main`.
  - Do not pass a repository path positionally (e.g. `vdiff /path/to/repo feature`).
    Use `vdiff --repo /path/to/repo feature`.
  - When invoking via `cargo run`, place Cargo flags before `--` and all vdiff flags/target after `--`.

Examples:
  vdiff NOW
  vdiff HEAD
  vdiff a1b2c3d
  vdiff feature/my-branch
  vdiff main..feature/my-branch
  vdiff main...feature/my-branch
  vdiff feature/my-branch --base main
  vdiff HEAD --repo /path/to/repo --port 8080 --no-open
  vdiff HEAD --agent agy

Running via Cargo:
  cargo run -- NOW
  cargo run -- feature/my-branch
  cargo run -- --repo /path/to/repo feature/my-branch
  cargo run -- --base main --no-open feature/my-branch";

/// Browser-based git diff viewer with dependency analysis, LLM summaries, and coding agent insights.
#[derive(Clone, Parser)]
#[command(
    name = "vdiff",
    version,
    about,
    after_help = SHORT_AFTER_HELP,
    after_long_help = LONG_AFTER_HELP
)]
pub struct Cli {
    /// Target git commit SHA, branch name, tag, HEAD, NOW (uncommitted changes), or range (A..B or A...B).
    #[arg(
        long_help = "\
Target git commit SHA, branch name, tag, HEAD, NOW (uncommitted changes), or range (A..B or A...B).

Pass a single positional target:
  - `NOW`: diffs current uncommitted working-tree changes against HEAD (or `--base <REF>`)
  - Branch (e.g. `feature/foo`): diffs against merge-base with main/master
  - Commit / tag / `HEAD`: diffs against its parent commit
  - Range (`A..B` or `A...B`): diffs across the specified range

To specify a custom base ref or repository path, use `--base <REF>` or `--repo <PATH>`
rather than adding extra positional arguments."
    )]
    pub target: String,

    /// Explicit base git ref to diff against (cannot be combined with range syntax in TARGET).
    ///
    /// Example: `vdiff feature/foo --base main` (do not pass the base ref as a second positional argument).
    #[arg(long)]
    pub base: Option<String>,

    /// Path to the git repository (defaults to current directory).
    ///
    /// Example: `vdiff --repo /path/to/repo feature/foo` (do not pass the path positionally).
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

    /// Coding agent to run for diff insights (agy or pi; defaults to pi).
    #[arg(long, value_enum, env = "VDIFF_AGENT", default_value = "pi")]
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid_and_help_includes_invocation_examples() {
        Cli::command().debug_assert();

        let mut cmd = Cli::command();
        let short_help = cmd.render_help().to_string();
        assert!(short_help.contains("Examples:"));
        assert!(short_help.contains("vdiff NOW"));
        assert!(short_help.contains("cargo run --"));
        assert!(short_help.contains("--base main"));
        assert!(short_help.contains("--repo /path/to/repo"));

        let long_help = cmd.render_long_help().to_string();
        assert!(long_help.contains("Target resolution:"));
        assert!(long_help.contains("`NOW`"));
        assert!(long_help.contains("Common mistakes:"));
        assert!(long_help.contains("Running via Cargo:"));
        assert!(long_help.contains("vdiff accepts exactly ONE positional argument"));

        // Default agent is pi when not specified
        let default_cli = Cli::try_parse_from(["vdiff", "HEAD"]).expect("parse default cli");
        assert_eq!(default_cli.agent, Some(AgentKind::Pi));

        let now_cli = Cli::try_parse_from(["vdiff", "NOW"]).expect("parse NOW cli");
        assert_eq!(now_cli.target, "NOW");

        // Explicit --agent overrides default
        let agy_cli =
            Cli::try_parse_from(["vdiff", "--agent", "agy", "HEAD"]).expect("parse agy cli");
        assert_eq!(agy_cli.agent, Some(AgentKind::Agy));
    }
}
