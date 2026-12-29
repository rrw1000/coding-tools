use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::net::TcpListener;
use vdiff::agent::AgentConfig;
use vdiff::cli::Cli;
use vdiff::deps::analyze_dependencies_with_sources;
use vdiff::git::{load_diff, load_head_sources};
use vdiff::openai::{
    probe_local_llama_server, resolve_openai_config, OpenAiClient, OpenAiConfig,
    DEFAULT_LOCAL_LLAMA_PORT,
};
use vdiff::server::{
    build_router, format_server_url, is_loopback_bind_host, trigger_agent_run, AppState,
};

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

    let initial_openai = OpenAiConfig {
        api_key: cli.openai_api_key.clone(),
        base_url: cli.openai_base_url.clone(),
        model: cli.openai_model.clone(),
    };
    let (local_llama_url, used_local_llama) = if !initial_openai.is_configured() {
        let found = probe_local_llama_server(
            DEFAULT_LOCAL_LLAMA_PORT,
            Duration::from_millis(300),
        )
        .await;
        let is_found = found.is_some();
        (found, is_found)
    } else {
        (None, false)
    };
    let openai_config = resolve_openai_config(
        initial_openai.api_key,
        initial_openai.base_url,
        initial_openai.model,
        local_llama_url,
    );
    let openai = OpenAiClient::new(openai_config)?;

    let agent_model = Some(openai.config().model.clone()).filter(|m| !m.trim().is_empty());
    let agent_base_url = Some(openai.config().base_url.clone()).filter(|u| !u.trim().is_empty());
    let agent_api_key = openai.config().api_key.clone().filter(|k| !k.trim().is_empty());
    let agent_config = AgentConfig {
        kind: cli.agent,
        bin_override: cli.normalized_agent_bin(),
        model: agent_model,
        base_url: agent_base_url,
        api_key: agent_api_key,
        timeout_secs: cli.agent_timeout,
    };

    if !is_loopback_bind_host(&cli.host) {
        eprintln!(
            "vdiff warning: binding to non-loopback host '{}' exposes the local diff viewer and API on the network. Use 127.0.0.1 or ::1 unless remote access is intentional.",
            cli.host
        );
    }

    let auto_run_agent = agent_config.is_configured() && !cli.no_auto_agent;
    let state = AppState::new_with_host(
        diff,
        deps,
        repo_root,
        openai,
        agent_config,
        Some(cli.host.as_str()),
    );

    let listener = TcpListener::bind((cli.host.as_str(), cli.port))
        .await
        .with_context(|| format!("failed to bind HTTP server to '{}:{}'", cli.host, cli.port))?;
    let local_addr = listener.local_addr()?;
    let url = format_server_url(local_addr);

    let format_sha_with_refs = |short: &str, refs: &[String]| -> String {
        if refs.is_empty() {
            short.to_string()
        } else {
            format!("{short} ({})", refs.join(", "))
        }
    };
    println!(
        "vdiff serving {} ({}..{})",
        state.diff.metadata.repo_name,
        format_sha_with_refs(
            &state.diff.metadata.base_short_sha,
            &state.diff.metadata.base_refs,
        ),
        format_sha_with_refs(
            &state.diff.metadata.head_short_sha,
            &state.diff.metadata.head_refs,
        ),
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
        if used_local_llama {
            format!(
                "configured via local llama server ({})",
                state.openai.config().base_url
            )
        } else if state.openai.config().is_configured() {
            "configured".to_string()
        } else {
            "not configured — set OPENAI_API_KEY, --openai-base-url, or start a local llama server on port 9931".to_string()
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

    match cmd {
        Ok(mut child) => {
            // Reap the launcher child process asynchronously so it never becomes a zombie.
            let _ = std::thread::Builder::new()
                .name("vdiff-browser-reaper".to_string())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(err) => {
            eprintln!("Note: could not automatically open browser ({err}); open {url} manually.");
        }
    }
}
