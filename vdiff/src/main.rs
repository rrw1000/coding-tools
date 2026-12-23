use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tokio::net::TcpListener;
use vdiff::agent::AgentConfig;
use vdiff::cli::Cli;
use vdiff::deps::analyze_dependencies_with_sources;
use vdiff::git::{load_diff, load_head_sources};
use vdiff::openai::{OpenAiClient, OpenAiConfig};
use vdiff::server::{build_router, trigger_agent_run, AppState};

const MAX_SOURCE_BYTES_FOR_DEPS: usize = 256 * 1024;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let diff = load_diff(&cli.repo, &cli.target, cli.base.as_deref())
        .with_context(|| format!("failed to load diff for target '{}'", cli.target))?;

    let repo_root = PathBuf::from(&diff.metadata.repo_root);
    let head_sources = load_head_sources(
        &repo_root,
        &diff.metadata.head_sha,
        &diff.files,
        MAX_SOURCE_BYTES_FOR_DEPS,
    );
    let deps = analyze_dependencies_with_sources(&diff.files, Some(&head_sources));

    let openai_config = OpenAiConfig {
        api_key: cli.openai_api_key.clone(),
        base_url: cli.openai_base_url.clone(),
        model: cli.openai_model.clone(),
    };
    let openai = OpenAiClient::new(openai_config)?;

    let agent_config = AgentConfig {
        kind: cli.agent,
        bin_override: cli.agent_bin.clone(),
        timeout_secs: cli.agent_timeout,
    };

    let auto_run_agent = agent_config.is_configured() && !cli.no_auto_agent;
    let state = AppState::new(diff, deps, repo_root, openai, agent_config);

    let bind_addr = format!("{}:{}", cli.host, cli.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind HTTP server to '{bind_addr}'"))?;
    let local_addr = listener.local_addr()?;
    let url = format!("http://{}:{}", local_addr.ip(), local_addr.port());

    println!(
        "vdiff serving {} ({}..{})",
        state.diff.metadata.repo_name,
        state.diff.metadata.base_short_sha,
        state.diff.metadata.head_short_sha
    );
    println!(
        "  Files: {} (+{} / -{}) | Disjoint sections: {} ({} coupled, {} standalone)",
        state.diff.stats.files_changed,
        state.diff.stats.additions,
        state.diff.stats.deletions,
        state.deps.total_sections,
        state.deps.coupled_sections,
        state.deps.standalone_sections
    );
    if let Some(kind) = state.agent_config.kind {
        println!(
            "  Coding agent: {} ({})",
            kind,
            if auto_run_agent {
                "running in background"
            } else {
                "ready on demand"
            }
        );
    }
    println!(
        "  OpenAI API: {} (model: {})",
        if state.openai.config().is_configured() {
            "configured"
        } else {
            "not configured — set OPENAI_API_KEY or --openai-base-url"
        },
        state.openai.config().model
    );
    println!("  URL: {url}");
    println!("  Press Ctrl-C to stop.");

    if auto_run_agent {
        let _ = trigger_agent_run(state.clone()).await;
    }

    if !cli.no_open {
        open_browser(&url);
    }

    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server failed")?;

    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    eprintln!("\nShutting down vdiff...");
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = Command::new("open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn();

    #[cfg(target_os = "windows")]
    let cmd = Command::new("cmd")
        .args(["/C", "start", "", url])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let cmd = Command::new("xdg-open")
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    if let Err(err) = cmd {
        eprintln!("Note: could not automatically open browser ({err}); open {url} manually.");
    }
}
