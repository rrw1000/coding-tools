# vdiff

A self-contained, browser-based Git diff viewer written in Rust. Point `vdiff` at a commit, branch, tag, or commit range in any Git repository to inspect changes in a responsive web UI with:

- **Raw Diff & Collapsible Directory Tree**: Hierarchical directory tree sidebar with aggregated `+N / -M` counts, path/status/directory filters, collapsible file cards (plus Expand All / Collapse All), and Unified or Split (side-by-side) diff rendering.
- **Disjoint Dependency Sections**: Deterministic, language-aware static dependency analysis (Rust, JS/TS, Python, Go, C/C++ imports, modules, and cross-file symbol definitions/references) partitioned into strictly disjoint connected components with inline SVG dependency graphs and clickable links straight to the raw diff.
- **Hierarchical LLM Summary**: Calls any OpenAI-compatible `/chat/completions` endpoint to produce a collapsible hierarchical summary split into **Functionality** and **Implementation Strategy** sections, with clickable file/line links into the raw diff.
- **Coding Agent Insights (`agy` / `pi`)**: Asynchronously runs your configured coding agent (`agy` or `pi`) in read-only mode to surface structured risks, bugs, architecture notes, and suggestions with clickable file/line links.
- **Ask a Question**: Multi-turn Q&A chat backed by the OpenAI-compatible API with diff context budgeting, optional per-file focus, safe markdown rendering, and clickable file links.

## Building

```bash
cd vdiff
cargo build --release
```

The resulting binary (`target/release/vdiff`) embeds all frontend assets (`index.html`, `styles.css`, `app.js`) with zero external CDNs or Node build steps.

## Usage

```bash
# Diff current uncommitted working-tree changes against HEAD
vdiff NOW

# Diff a single commit (against its parent, or empty tree for root commits)
vdiff HEAD
vdiff a1b2c3d

# Diff a branch against its merge-base with main/master
vdiff feature/my-branch

# Diff an explicit range (two-dot or three-dot) or explicit base
vdiff main..feature/my-branch
vdiff main...feature/my-branch
vdiff feature/my-branch --base main

# Run in a specific repository without auto-opening a browser
vdiff HEAD --repo /path/to/repo --port 8080 --no-open

# Run with a coding agent (agy or pi)
vdiff HEAD --agent agy
vdiff HEAD --agent pi

# Run with OpenAI or a local OpenAI-compatible server (Ollama, llama.cpp, vLLM)
OPENAI_API_KEY=sk-... vdiff HEAD
OPENAI_BASE_URL=http://127.0.0.1:8080/v1 OPENAI_MODEL=qwen2.5-coder vdiff HEAD
```

### CLI Options

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `<TARGET>` | — | *(required)* | Commit SHA, branch, tag, `HEAD`, `NOW` (uncommitted changes vs `HEAD`), `A..B`, or `A...B` |
| `--base <REF>` | — | — | Explicit base ref to diff against |
| `--repo <PATH>` | — | `.` | Path inside the target git repository |
| `--host <HOST>` | — | `127.0.0.1` | HTTP bind host |
| `--port <PORT>` | — | `0` | HTTP bind port (`0` selects an available port) |
| `--no-open` | — | `false` | Do not automatically launch the browser |
| `--agent <agy\|pi>` | `VDIFF_AGENT` | — | Coding agent to run for diff insights |
| `--agent-bin <PATH>` | `VDIFF_AGENT_BIN` | — | Custom binary path for the coding agent (CLI/env only) |
| `--agent-timeout <SECS>` | — | `180` | Execution timeout for the coding agent |
| `--no-auto-agent` | — | `false` | Wait for manual trigger from UI instead of running agent on startup |
| `--openai-api-key <KEY>` | `OPENAI_API_KEY` | — | API key for the OpenAI-compatible endpoint |
| `--openai-base-url <URL>` | `OPENAI_BASE_URL` | `https://api.openai.com/v1` | Base URL for the OpenAI-compatible endpoint |
| `--openai-model <MODEL>` | `OPENAI_MODEL` | `gpt-4o-mini` | Model name for Summary and Ask a Question |

## Architecture

- `src/cli.rs` — CLI argument and environment variable definitions (`clap`).
- `src/git.rs` — Safe `git` target resolution (dash-ref validation, no shell invocation, root commit empty-tree handling, branch merge-base, ranges, metadata).
- `src/diff.rs` — Structured unified diff parser (added/modified/deleted/renamed/copied/binary files, hunks, line numbers, language detection).
- `src/tree.rs` — Hierarchical directory tree builder with recursive stats aggregation.
- `src/deps.rs` — Language-aware dependency graph extraction and Union-Find disjoint connected-component partitioning.
- `src/agent.rs` — Async `agy` / `pi` coding agent runner with JSON, NDJSON stream-json, and markdown fallback parsing.
- `src/openai.rs` — OpenAI-compatible client for hierarchical summaries (`Functionality` & `Implementation Strategy`) and multi-turn diff Q&A with context budgeting and secret redaction.
- `src/server.rs` — Axum HTTP API and embedded static asset server with `Host`/`Origin`/`Sec-Fetch-Site` DNS-rebinding & CSRF protection, request body & concurrency limits, `Cache-Control: no-store`, and strict CSP.
- `assets/` — Self-contained HTML, CSS, and pure-DOM JavaScript frontend (zero `innerHTML` on untrusted content).

## Security & Hardening

- **Git safety**: All `git` subprocesses run without a shell using `--no-pager`, `--end-of-options`, `--no-ext-diff`, `--no-textconv`, explicit `a/`/`b/` prefixes (`-c diff.noprefix=false -c diff.mnemonicPrefix=false`), and bounded stdout/stderr/blob reads.
- **Coding agent sandboxing**: `agy` runs with `--mode plan --sandbox --disable-slash-commands --output-format text --print`, and `pi` runs with `--tools read,grep,find,ls --no-session --print`. Diff content is wrapped in `<untrusted_diff>` delimiters, capped below 90 KiB for CLI argv safety, and executed in its own Unix process group so timeouts terminate grandchild processes cleanly.
- **HTTP & API hardening**: Enforces `Host` allowlisting (loopback + configured `--host`), `Origin`/`Sec-Fetch-Site` checks, `Content-Type: application/json` or `X-Vdiff-Request: 1` on `POST /api/*`, 64 KiB API body limits, `/api/ask` concurrency semaphore, validated `--openai-base-url` (http/https only, no redirects), and automatic API key scrubbing in error messages and debug output.

## Running Tests

```bash
cd vdiff
cargo test
cargo clippy --all-targets
```
