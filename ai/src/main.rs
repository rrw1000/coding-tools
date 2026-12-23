use ai::swarm::coordinator::{
    build_first_coordinator_invocation, format_swarm_limits_summary,
    run_coordinated_swarm_with_log_and_tracker, CoordinatedSwarmOptions, ManagedAgentState,
};
use ai::swarm::git::{
    ensure_git_repository, merge_swarm_branches, stage_and_commit, validate_branch_name,
    write_commit_message, BranchMergeMethod, GitRepoInfo, GitReviewInspector, GitWorktreeInspector,
    SwarmBranchOutcome, SwarmGitGuard, SwarmGitPlan, SwarmMergeOutcome,
};
use ai::swarm::{
    build_first_invocation, run_agent_loop_with_log, run_merge_agent_loop_with_log_and_tracker,
    validate_agent_command, validate_agent_name, AgentOptions, MergeAgentOptions,
    DEFAULT_MAX_ITERATIONS,
};
use ai::usage::{SwarmTokenReport, TokenUsageTracker};
use ai::comms::{
    allocate_socket_dir_path, build_comms_server_plan, start_comms_server_with_log,
    COMMS_LOG_FILENAME,
};
use ai::isolate::config::{
    default_config_path, ensure_default_config, load_config, BackendKind, Config, ToolName,
    WorkdirAccess,
};
use ai::isolate::credentials::stage_agy_host_credentials;
use ai::isolate::image::{
    ensure_docker_image_ready_for, ensure_docker_image_ready_with_pi, run_image_build,
};
use ai::isolate::runner::{
    build_invocation, resolve_commdir, resolve_docker_target, shell_escape, HostContext,
    InvocationOverrides,
};
use ai::mcp::{
    next_mcp_tunnel_port, plan_mcp_forwarding_dry_run_with_pi_host,
    prepare_mcp_forwarding_with_pi_host, resolve_host_pi_mcp_passthrough, resolve_mcp_servers,
    MCP_TUNNEL_BASE_PORT,
};
use ai::project::{
    create_project_file, load_project, NewProjectOptions, ResolvedAgentInstance,
    DEFAULT_AGENT_COMMAND,
};
use ai::review::{
    build_first_review_invocation, format_review_report, run_review_loop_with_log, ReviewOptions,
    DEFAULT_REVIEW_AGENT, DEFAULT_REVIEW_MAX_ITERATIONS,
};
use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// CLI toolkit for AI workflows, including isolated command execution.
#[derive(Debug, Parser)]
#[command(name = "ai", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Build the 'isolate' Docker image (Ubuntu with up-to-date bun, node, and rust tools)
    Build(BuildArgs),

    /// Forcibly rebuild the 'isolate' Docker image from scratch without cache
    Rebuild(BuildArgs),

    /// Run a configured command inside an isolated container restricted to a target directory
    #[command(disable_help_subcommand = true)]
    Isolate(IsolateArgs),

    /// Run a single AI coding agent autonomously inside an isolated container for a directory
    Agent(AgentArgs),

    /// Manage project YAML files (cwd, commdir, agent name, and prompt)
    Project(ProjectArgs),

    /// Run a swarm of one or more autonomous AI coding agents inside isolated containers
    Swarm(SwarmArgs),

    /// Run an AI code review for style, logic, and security issues inside a read-only isolated container
    Review(ReviewArgs),
}

#[derive(Debug, Args)]
pub struct ProjectArgs {
    #[command(subcommand)]
    pub command: ProjectCommands,
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommands {
    /// Create a new default project YAML file
    New(ProjectNewArgs),
}

#[derive(Debug, Args)]
pub struct ProjectNewArgs {
    /// Target working directory to write into the project YAML (default: .)
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,

    /// Shared inter-agent communication directory to write into the project YAML (default: ./comms)
    #[arg(long, value_name = "DIR")]
    pub commdir: Option<String>,

    /// Agent name to write into the project YAML (default: derived from filename/directory)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Target git branch to merge completed swarm work into (default: main)
    #[arg(long, value_name = "BRANCH")]
    pub branch: Option<String>,

    /// Initial prompt text to write into the project YAML
    #[arg(long, value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Overwrite the project YAML file if it already exists
    #[arg(short, long)]
    pub force: bool,

    /// Filename to write the project YAML to
    #[arg(value_name = "FILENAME")]
    pub path: PathBuf,
}

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// Ubuntu base image version (default: 26.04)
    #[arg(long, value_name = "VERSION")]
    pub ubuntu: Option<String>,

    /// Print the docker build command and generated Dockerfile without running it
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct IsolateArgs {
    /// Path to configuration YAML file (default: ~/.config/ai/isolate.yaml)
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override the container backend (docker or bwrap)
    #[arg(long, value_enum)]
    pub backend: Option<BackendKind>,

    /// Print the container command that would be executed without running it
    #[arg(long)]
    pub dry_run: bool,

    /// List configured commands and exit
    #[arg(short, long)]
    pub list: bool,

    /// Directory to expose inside the container
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Command name followed by arguments passed verbatim to it
    #[command(subcommand)]
    pub command: Option<ExternalCommand>,
}

#[derive(Debug, Args)]
pub struct AgentArgs {
    /// Path to configuration YAML file (default: ~/.config/ai/isolate.yaml)
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override the container backend (docker or bwrap)
    #[arg(long, value_enum)]
    pub backend: Option<BackendKind>,

    /// Print the container command for the first iteration without running it
    #[arg(long)]
    pub dry_run: bool,

    /// Maximum number of autonomous iterations per worker agent before stopping
    #[arg(long, default_value_t = DEFAULT_MAX_ITERATIONS, value_name = "N")]
    pub max_iterations: usize,

    /// Maximum number of coordinator turns before stopping (default: coordinator.max_iterations or 20)
    #[arg(long, value_name = "N")]
    pub coordinator_max_iterations: Option<usize>,

    /// Skip the interactive commit approval prompt and leave changes in the working tree
    #[arg(long)]
    pub no_prompt: bool,

    /// Also write the per-iteration agent activity log to a file
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Agent command to run (default: 'agy'; supported: 'agy', 'pi')
    #[arg(long, default_value = DEFAULT_AGENT_COMMAND, value_name = "COMMAND")]
    pub command: String,

    /// Mount DIR read-only inside the container
    #[arg(long)]
    pub readonly: bool,

    /// Directory to expose inside the container
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Task prompt for the agent
    #[arg(value_name = "PROMPT", required = true, num_args = 1..)]
    pub prompt: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SwarmArgs {
    /// Path to configuration YAML file (default: ~/.config/ai/isolate.yaml)
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override the container backend (docker or bwrap)
    #[arg(long, value_enum)]
    pub backend: Option<BackendKind>,

    /// Print the container command for the first iteration without running it
    #[arg(long)]
    pub dry_run: bool,

    /// Maximum number of autonomous iterations per worker agent before stopping
    #[arg(long, default_value_t = DEFAULT_MAX_ITERATIONS, value_name = "N")]
    pub max_iterations: usize,

    /// Maximum number of coordinator turns before stopping (default: coordinator.max_iterations or 20)
    #[arg(long, value_name = "N")]
    pub coordinator_max_iterations: Option<usize>,

    /// Skip the interactive commit approval prompt and leave changes in the working tree
    #[arg(long)]
    pub no_prompt: bool,

    /// Also write the per-iteration agent activity log to a file
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Also write the JSON token usage report to a file when the swarm terminates
    #[arg(long, value_name = "PATH")]
    pub token_report: Option<PathBuf>,

    /// Override the agent name (single-agent mode when no multi-agent 'agents' stanza is set)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Override the target git branch to merge completed swarm work into (created if it does not exist)
    #[arg(long, value_name = "BRANCH")]
    pub branch: Option<String>,

    /// Path to project YAML file defining cwd, commdir, prompt, and optional agents composition
    #[arg(value_name = "PROJECT")]
    pub project: PathBuf,

    /// Optional agent command override (defaults to per-agent command in project YAML, or 'agy'; supported: 'agy', 'pi')
    #[arg(value_name = "COMMAND")]
    pub command: Option<String>,

    /// Optional task prompt overriding the shared prompt defined in the project YAML
    #[arg(value_name = "PROMPT", num_args = 0..)]
    pub prompt: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ReviewArgs {
    /// Path to configuration YAML file (default: ~/.config/ai/isolate.yaml)
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override the container backend (docker or bwrap)
    #[arg(long, value_enum)]
    pub backend: Option<BackendKind>,

    /// Print the container command for the first review pass without running it
    #[arg(long)]
    pub dry_run: bool,

    /// Git ref/commit to review changes against (e.g. main, HEAD~1)
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,

    /// Maximum number of autonomous review iterations before stopping
    #[arg(long, default_value_t = DEFAULT_REVIEW_MAX_ITERATIONS, value_name = "N")]
    pub max_iterations: usize,

    /// Also write the final code review report to a file
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Also write the per-iteration review activity log to a file
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Override the reviewer agent name defined in the project YAML
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Agent command to run (default: project coordinator.command or 'agy'; supported: 'agy', 'pi')
    #[arg(long, value_name = "COMMAND")]
    pub command: Option<String>,

    /// Path to project YAML file defining cwd, commdir, name, and prompt
    #[arg(value_name = "PROJECT")]
    pub project: PathBuf,

    /// Optional review instructions/focus overriding the prompt defined in the project YAML
    #[arg(value_name = "FOCUS", num_args = 0..)]
    pub focus: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum ExternalCommand {
    #[command(external_subcommand)]
    Run(Vec<String>),
}

fn load_or_init_config(config_path: Option<&Path>, home: &Path) -> Result<(Config, PathBuf)> {
    match config_path {
        Some(path) => Ok((load_config(path)?, path.to_path_buf())),
        None => {
            let path = default_config_path(home);
            if ensure_default_config(&path)? {
                eprintln!("Created default configuration at '{}'", path.display());
            }
            Ok((load_config(&path)?, path))
        }
    }
}

fn print_isolate_help() -> Result<()> {
    let mut root = Cli::command();
    root.build();
    if let Some(sub) = root.find_subcommand_mut("isolate") {
        sub.print_help()?;
    } else {
        root.print_help()?;
    }
    println!();
    Ok(())
}

fn run_isolate(args: IsolateArgs) -> Result<()> {
    let ctx = HostContext::from_current_env()?;
    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;

    if args.list {
        for (name, cmd) in &config.commands {
            let backend = cmd.backend.unwrap_or(config.backend);
            let backend_str = match backend {
                BackendKind::Docker => "docker",
                BackendKind::Bwrap => "bwrap",
            };
            println!("{name}\t({backend_str})\t{}", cmd.bin);
        }
        return Ok(());
    }

    let Some(dir) = args.dir else {
        print_isolate_help()?;
        bail!("missing DIR and COMMAND");
    };
    let Some(ExternalCommand::Run(command_and_args)) = args.command else {
        print_isolate_help()?;
        bail!("missing COMMAND");
    };
    let Some((cmd_name, user_args)) = command_and_args.split_first() else {
        bail!("missing COMMAND");
    };

    let ctx = ctx.with_workdir(&dir)?;
    let tool = ToolName::from_command(cmd_name);
    let staged_creds = if tool == ToolName::Agy && !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };
    let mut overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        docker_container_name: None,
        workdir_access: None,
        comms_socket_dir: None,
        extra_mounts: Vec::new(),
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
        ..InvocationOverrides::default()
    };

    let host_pi_mcp = if tool == ToolName::Pi {
        let mcp_backend = args
            .backend
            .or_else(|| config.commands.get(cmd_name).and_then(|c| c.backend))
            .unwrap_or(config.backend);
        let mcp_block_local_network = resolve_docker_target(&config, cmd_name, &overrides)?
            .is_some_and(|t| t.block_local_network);
        resolve_host_pi_mcp_passthrough(
            &ctx,
            mcp_backend,
            mcp_block_local_network,
            MCP_TUNNEL_BASE_PORT,
            &BTreeSet::new(),
        )?
    } else {
        None
    };

    if args.dry_run {
        if host_pi_mcp.is_some() {
            let mcp_dry_plan =
                plan_mcp_forwarding_dry_run_with_pi_host(&[], host_pi_mcp.as_ref(), &ctx);
            mcp_dry_plan.apply_to_overrides(&mut overrides);
        }
        let invocation = build_invocation(&config, cmd_name, user_args, &overrides, &ctx)?;
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    if let Some(target) = resolve_docker_target(&config, cmd_name, &overrides)? {
        ensure_docker_image_ready_with_pi(
            &target.image,
            target.block_local_network,
            false,
            target.require_pi,
            Some(&config_path),
        )?;
    }

    let staged_mcp = prepare_mcp_forwarding_with_pi_host(&[], host_pi_mcp.as_ref(), &ctx)?;
    if let Some(ref mcp) = staged_mcp {
        mcp.apply_to_overrides(&mut overrides);
    }

    let invocation = build_invocation(&config, cmd_name, user_args, &overrides, &ctx)?;

    if staged_creds
        .as_ref()
        .is_some_and(|c| c.has_temp_files())
        || staged_mcp.is_some()
    {
        let code = invocation.run_interactive()?;
        drop(staged_mcp);
        drop(staged_creds);
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    invocation.exec()
}

fn run_project(args: ProjectArgs) -> Result<()> {
    match args.command {
        ProjectCommands::New(new_args) => {
            let created = create_project_file(&NewProjectOptions {
                path: new_args.path,
                name: new_args.name,
                cwd: new_args.cwd,
                commdir: new_args.commdir,
                branch: new_args.branch,
                prompt: new_args.prompt,
                force: new_args.force,
            })?;
            println!("Created project configuration at '{}'", created.display());
            Ok(())
        }
    }
}

fn run_agent(args: AgentArgs) -> Result<()> {
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    validate_agent_command(&args.command)?;
    let prompt = args.prompt.join(" ");
    if prompt.trim().is_empty() {
        bail!("PROMPT cannot be empty");
    }

    let ctx = HostContext::from_current_env()?;
    let is_interactive = ctx.is_tty;
    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;
    let ctx = ctx.with_workdir(&args.dir)?;

    let tool = ToolName::from_command(&args.command);
    let staged_creds = if tool == ToolName::Agy && !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let mut overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        docker_container_name: None,
        workdir_access: args.readonly.then_some(WorkdirAccess::ReadOnly),
        comms_socket_dir: None,
        extra_mounts: Vec::new(),
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
        ..InvocationOverrides::default()
    };

    let host_pi_mcp = if tool == ToolName::Pi {
        let mcp_backend = args
            .backend
            .or_else(|| config.commands.get(&args.command).and_then(|c| c.backend))
            .unwrap_or(config.backend);
        let mcp_block_local_network = resolve_docker_target(&config, &args.command, &overrides)?
            .is_some_and(|t| t.block_local_network);
        resolve_host_pi_mcp_passthrough(
            &ctx,
            mcp_backend,
            mcp_block_local_network,
            MCP_TUNNEL_BASE_PORT,
            &BTreeSet::new(),
        )?
    } else {
        None
    };

    let inspector = GitWorktreeInspector;
    if args.dry_run {
        if host_pi_mcp.is_some() {
            let mcp_dry_plan =
                plan_mcp_forwarding_dry_run_with_pi_host(&[], host_pi_mcp.as_ref(), &ctx);
            mcp_dry_plan.apply_to_overrides(&mut overrides);
        }
        let opts = AgentOptions {
            command: args.command.clone(),
            name: "agent".to_string(),
            comms_socket_dir: None,
            teammates: Vec::new(),
            git_coord: None,
            prompt,
            max_iterations: args.max_iterations,
            overrides,
        };
        let invocation = build_first_invocation(&config, &opts, &ctx, &inspector)?;
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    if let Some(target) = resolve_docker_target(&config, &args.command, &overrides)? {
        ensure_docker_image_ready_with_pi(
            &target.image,
            target.block_local_network,
            false,
            target.require_pi,
            Some(&config_path),
        )?;
    }

    let staged_mcp = prepare_mcp_forwarding_with_pi_host(&[], host_pi_mcp.as_ref(), &ctx)?;
    if let Some(ref mcp) = staged_mcp {
        mcp.apply_to_overrides(&mut overrides);
    }

    let opts = AgentOptions {
        command: args.command.clone(),
        name: "agent".to_string(),
        comms_socket_dir: None,
        teammates: Vec::new(),
        git_coord: None,
        prompt,
        max_iterations: args.max_iterations,
        overrides,
    };

    let mut log_writer = DualWriter::new(args.log_file.as_deref())?;
    let result = run_agent_loop_with_log(
        &config,
        &opts,
        &ctx,
        &inspector,
        &mut log_writer,
        |inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
    )?;
    drop(staged_mcp);

    let iter_label = if result.iterations_run == 1 {
        "iteration"
    } else {
        "iterations"
    };
    println!(
        "\n=== Agent Completed ({} {}) ===",
        result.iterations_run, iter_label
    );
    if result.history.iter().any(|h| h.usage.is_some()) {
        println!("Tokens: {}", result.token_usage);
    }

    if !result.summary.is_empty() {
        println!("\nSummary:\n{}", result.summary);
    }

    finalize_agent_changes(
        &ctx.cwd,
        &result.final_worktree,
        result.head_moved,
        &result.commit_message,
        args.log_file.as_deref(),
        is_interactive,
        args.no_prompt,
    )
}

fn run_swarm(args: SwarmArgs) -> Result<()> {
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    if let Some(0) = args.coordinator_max_iterations {
        bail!("--coordinator-max-iterations must be at least 1");
    }

    let cli_prompt = if !args.prompt.is_empty() {
        let joined = args.prompt.join(" ");
        if joined.trim().is_empty() {
            bail!("PROMPT cannot be empty");
        }
        Some(joined)
    } else {
        None
    };

    let ctx = HostContext::from_current_env()?;
    let project = load_project(&args.project, &ctx.home)?;
    let target_branch = match args.branch.as_deref() {
        Some(b) => {
            let trimmed = b.trim();
            validate_branch_name(trimmed).context("invalid --branch value")?;
            Some(trimmed.to_string())
        }
        None => project.branch.clone(),
    };
    let spec = project.resolve_swarm_spec(
        args.command.as_deref(),
        cli_prompt.as_deref(),
        args.name.as_deref(),
        args.max_iterations,
        args.coordinator_max_iterations,
    )?;
    let (commdir, _) = resolve_commdir(&project.commdir)?;

    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;
    let ctx = ctx.with_workdir(&project.cwd)?;
    // Swarms coordinate via per-agent git worktrees/branches sharing `.git`; require a git repo.
    let repo = ensure_git_repository(&ctx.cwd)?;

    let merge_command = args
        .command
        .as_deref()
        .unwrap_or(spec.coordinator.command.as_str());
    let swarm_uses_tool = |target_tool: ToolName| {
        ToolName::from_command(&spec.coordinator.command) == target_tool
            || spec
                .roles
                .iter()
                .any(|r| ToolName::from_command(&r.command) == target_tool)
            || (target_branch.is_some() && ToolName::from_command(merge_command) == target_tool)
    };
    let uses_pi = swarm_uses_tool(ToolName::Pi);
    let needs_agy_creds = !args.dry_run && swarm_uses_tool(ToolName::Agy);
    let staged_creds = if needs_agy_creds {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let mut base_overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        docker_container_name: None,
        workdir_access: None,
        comms_socket_dir: None,
        extra_mounts: Vec::new(),
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
        ..InvocationOverrides::default()
    };

    let mcp_backend = args
        .backend
        .or_else(|| {
            config
                .commands
                .get(&spec.coordinator.command)
                .and_then(|c| c.backend)
        })
        .unwrap_or(config.backend);
    let mut mcp_block_local_network = false;
    for cmd in std::iter::once(spec.coordinator.command.as_str())
        .chain(spec.roles.iter().map(|r| r.command.as_str()))
    {
        if let Some(target) = resolve_docker_target(&config, cmd, &base_overrides)? {
            if target.block_local_network {
                mcp_block_local_network = true;
                break;
            }
        }
    }
    let resolved_mcp = resolve_mcp_servers(
        &project.mcp_servers,
        &ctx,
        mcp_backend,
        mcp_block_local_network,
    )?;
    let host_pi_mcp = if uses_pi {
        let exclude_names: BTreeSet<String> =
            resolved_mcp.iter().map(|s| s.name.clone()).collect();
        resolve_host_pi_mcp_passthrough(
            &ctx,
            mcp_backend,
            mcp_block_local_network,
            next_mcp_tunnel_port(&resolved_mcp),
            &exclude_names,
        )?
    } else {
        None
    };

    let inspector = GitWorktreeInspector;

    if args.dry_run {
        let mcp_dry_plan = plan_mcp_forwarding_dry_run_with_pi_host(
            &resolved_mcp,
            host_pi_mcp.as_ref(),
            &ctx,
        );
        mcp_dry_plan.apply_to_overrides(&mut base_overrides);
        let preview_instances: Vec<ResolvedAgentInstance> = spec
            .roles
            .iter()
            .map(|r| ResolvedAgentInstance {
                name: format!("{}-1", r.name),
                role: r.name.clone(),
                command: r.command.clone(),
                prompt: r.prompt.clone(),
                readonly: r.readonly,
                max_iterations: r.max_iterations,
            })
            .collect();
        let git_plan = SwarmGitPlan::build(repo, &preview_instances)
            .with_target_branch(target_branch.clone());
        let placeholder_sock_dir = allocate_socket_dir_path(&ctx);
        let comms_plan = build_comms_server_plan(
            &config,
            args.backend,
            None,
            &commdir,
            &placeholder_sock_dir,
            &ctx,
        )?;
        let base_desc = match &git_plan.repo.base_branch {
            Some(b) => format!("{} ({})", git_plan.repo.base_head_short, b),
            None => git_plan.repo.base_head_short.clone(),
        };
        let target_desc = match &target_branch {
            Some(tb) => format!(", target branch: {tb}"),
            None => String::new(),
        };
        println!(
            "# Swarm git repo: {} (base: {}{})",
            git_plan.repo.repo_root.display(),
            base_desc,
            target_desc
        );
        println!("# Swarm limits: {}", format_swarm_limits_summary(&spec));
        if !mcp_dry_plan.summary_lines.is_empty() {
            println!("# MCP servers:");
            for line in &mcp_dry_plan.summary_lines {
                println!("#   - {line}");
            }
        }
        println!("# Comms server (logs to {})", commdir.display());
        println!("{}", comms_plan.invocation.format_shell_command());

        let coord_opts = CoordinatedSwarmOptions {
            spec: spec.clone(),
            comms_socket_dir: placeholder_sock_dir.clone(),
            base_overrides: base_overrides.clone(),
        };
        let coord_inv =
            build_first_coordinator_invocation(&config, &coord_opts, &git_plan, &ctx)?;
        println!(
            "\n# Coordinator '{}' [read-only] (max_iterations: {})",
            spec.coordinator.name, spec.coordinator.max_iterations
        );
        println!("{}", coord_inv.format_shell_command());

        for (role, inst) in spec.roles.iter().zip(preview_instances.iter()) {
            let mut overrides = base_overrides.clone();
            if inst.readonly {
                overrides.workdir_access = Some(WorkdirAccess::ReadOnly);
            }
            overrides
                .extra_mounts
                .extend(git_plan.extra_mounts_for(&inst.name));
            let mut agent_ctx = ctx.clone();
            let branch_tag = if let Some(ws) = git_plan.workspace_for(&inst.name) {
                agent_ctx.cwd = ws.workdir.clone();
                match &ws.branch {
                    Some(b) => format!(" [branch: {b}]"),
                    None => " [read-only]".to_string(),
                }
            } else if inst.readonly {
                " [read-only]".to_string()
            } else {
                String::new()
            };
            let opts = AgentOptions {
                command: inst.command.clone(),
                name: inst.name.clone(),
                comms_socket_dir: Some(placeholder_sock_dir.clone()),
                teammates: vec![spec.coordinator.name.clone()],
                git_coord: Some(git_plan.git_context_for(&inst.name)),
                prompt: inst.prompt.clone(),
                max_iterations: inst.max_iterations,
                overrides,
            };
            let invocation = build_first_invocation(&config, &opts, &agent_ctx, &inspector)?;
            let total_tag = match role.max_total {
                Some(mt) => format!(", max_total: {mt}"),
                None => String::new(),
            };
            println!(
                "\n# Worker role '{}' (max_concurrent: {}{}, sample instance '{}'){}",
                role.name, role.max_concurrent, total_tag, inst.name, branch_tag
            );
            println!("{}", invocation.format_shell_command());
        }
        return Ok(());
    }

    let mut checked_images: BTreeSet<String> = BTreeSet::new();
    let mut checked_targets: BTreeSet<(String, bool, bool)> = BTreeSet::new();
    let mut commands_to_check: Vec<&str> = vec![spec.coordinator.command.as_str()];
    for role in &spec.roles {
        commands_to_check.push(role.command.as_str());
    }
    if target_branch.is_some() {
        commands_to_check.push(merge_command);
    }
    for cmd in commands_to_check {
        if let Some(target) = resolve_docker_target(&config, cmd, &base_overrides)? {
            if checked_targets.insert((
                target.image.clone(),
                target.block_local_network,
                target.require_pi,
            )) {
                ensure_docker_image_ready_with_pi(
                    &target.image,
                    target.block_local_network,
                    true,
                    target.require_pi,
                    Some(&config_path),
                )?;
                checked_images.insert(target.image);
            }
        }
    }
    let comms_backend = args.backend.unwrap_or(config.backend);
    if comms_backend == BackendKind::Docker && !checked_images.contains(&config.docker.image) {
        ensure_docker_image_ready_for(&config.docker.image, false, true, Some(&config_path))?;
    }

    let staged_mcp =
        prepare_mcp_forwarding_with_pi_host(&resolved_mcp, host_pi_mcp.as_ref(), &ctx)?;
    if let Some(ref mcp) = staged_mcp {
        mcp.apply_to_overrides(&mut base_overrides);
    }

    let mut git_guard = SwarmGitGuard::new_dynamic(repo.clone(), target_branch.clone());
    let mut log_writer = SharedDualWriter::new(args.log_file.as_deref())?;
    let comms_guard = start_comms_server_with_log(
        &config,
        args.backend,
        None,
        &commdir,
        &ctx,
        Box::new(log_writer.clone()),
    )?;
    let comms_socket_dir = comms_guard.socket_dir().to_path_buf();

    let _ = writeln!(
        log_writer,
        "[ai swarm] Starting coordinator-managed swarm (coordinator: '{}')",
        spec.coordinator.name
    );
    let _ = writeln!(
        log_writer,
        "[ai swarm]   limits: {}",
        format_swarm_limits_summary(&spec)
    );
    if let Some(ref mcp) = staged_mcp {
        for line in mcp.summary_lines() {
            let _ = writeln!(log_writer, "[ai swarm]   mcp server: {line}");
        }
    }
    let _ = writeln!(
        log_writer,
        "[ai swarm]   git repository: {} (base: {})",
        repo.repo_root.display(),
        repo.base_head_short
    );
    if let Some(ref tb) = target_branch {
        let _ = writeln!(log_writer, "[ai swarm]   target branch: {tb}");
    }
    if repo.initially_dirty {
        let _ = writeln!(
            log_writer,
            "[ai swarm]   note: host working tree has uncommitted changes; agent worktrees branch from HEAD ({})",
            repo.base_head_short
        );
    }
    let _ = writeln!(
        log_writer,
        "[ai swarm]   comms log file: {}",
        commdir.join(COMMS_LOG_FILENAME).display()
    );
    let _ = log_writer.flush();

    let coord_opts = CoordinatedSwarmOptions {
        spec: spec.clone(),
        comms_socket_dir,
        base_overrides: base_overrides.clone(),
    };
    let usage_tracker = TokenUsageTracker::new();

    let run_result = run_coordinated_swarm_with_log_and_tracker(
        &config,
        &coord_opts,
        &ctx,
        &mut git_guard,
        &inspector,
        &mut log_writer,
        &usage_tracker,
        |_agent_name, inv, cancel, on_line| {
            inv.run_capturing_stdout_cancellable_with_line_cb(cancel, |line| on_line(line))
        },
    );
    drop(comms_guard);

    let outcome: Result<()> = match run_result {
        Ok(swarm_result) => {
            let fallback_pairs: Vec<(&str, Option<&str>)> = swarm_result
                .agents
                .iter()
                .map(|a| {
                    let msg = match &a.state {
                        ManagedAgentState::Completed { commit_message, .. } => {
                            Some(commit_message.as_str())
                        }
                        _ => None,
                    };
                    (a.name.as_str(), msg)
                })
                .collect();
            let skip_auto_commit: BTreeSet<String> = swarm_result
                .agents
                .iter()
                .filter(|a| !matches!(a.state, ManagedAgentState::Completed { .. }))
                .map(|a| a.name.clone())
                .collect();
            let branch_outcomes =
                git_guard.finalize_with_skip_auto_commit(&fallback_pairs, &skip_auto_commit);

            let turn_label = if swarm_result.coordinator_iterations == 1 {
                "turn"
            } else {
                "turns"
            };
            let worker_label = if swarm_result.agents.len() == 1 {
                "worker"
            } else {
                "workers"
            };
            println!(
                "\n=== Swarm Summary (coordinator '{}', {} {}, {} {}) ===",
                swarm_result.coordinator_name,
                swarm_result.coordinator_iterations,
                turn_label,
                swarm_result.agents.len(),
                worker_label,
            );
            if !swarm_result.coordinator_summary.is_empty() {
                println!(
                    "\nCoordinator summary:\n{}",
                    indent_block(&swarm_result.coordinator_summary, "  ")
                );
            }

            for agent in &swarm_result.agents {
                let access_tag = if agent.readonly { " [read-only]" } else { "" };
                match &agent.state {
                    ManagedAgentState::Completed {
                        iterations_run,
                        summary,
                        ..
                    } => {
                        let iter_label = if *iterations_run == 1 {
                            "iteration"
                        } else {
                            "iterations"
                        };
                        println!(
                            "\n- '{}' (role '{}'){} completed in {} {}",
                            agent.name, agent.role, access_tag, iterations_run, iter_label
                        );
                        if !summary.is_empty() {
                            println!("  Summary:\n{}", indent_block(summary, "    "));
                        }
                    }
                    ManagedAgentState::Stopped {
                        iterations_run,
                        summary,
                        reason,
                    } => {
                        let reason_tag = match reason {
                            Some(r) => format!(" (reason: {r})"),
                            None => String::new(),
                        };
                        println!(
                            "\n- '{}' (role '{}'){} stopped after {} iteration(s){}",
                            agent.name, agent.role, access_tag, iterations_run, reason_tag
                        );
                        if !summary.is_empty() {
                            println!("  Last summary:\n{}", indent_block(summary, "    "));
                        }
                    }
                    ManagedAgentState::Failed {
                        iterations_run,
                        error,
                    } => {
                        println!(
                            "\n- '{}' (role '{}'){} FAILED after {} iteration(s): {}",
                            agent.name, agent.role, access_tag, iterations_run, error
                        );
                    }
                    ManagedAgentState::Running => {
                        println!(
                            "\n- '{}' (role '{}'){} still running",
                            agent.name, agent.role, access_tag
                        );
                    }
                }
            }

            if !swarm_result.limit_rejections.is_empty() {
                println!(
                    "\nProgrammatically enforced limit rejections ({}):",
                    swarm_result.limit_rejections.len()
                );
                for rej in &swarm_result.limit_rejections {
                    println!("  - {rej}");
                }
            }

            let completed_names: BTreeSet<&str> = swarm_result
                .agents
                .iter()
                .filter(|a| matches!(a.state, ManagedAgentState::Completed { .. }))
                .map(|a| a.name.as_str())
                .collect();

            if target_branch.is_some() {
                let mergeable_outcomes: Vec<SwarmBranchOutcome> = branch_outcomes
                    .iter()
                    .filter(|b| completed_names.contains(b.agent_name.as_str()))
                    .cloned()
                    .collect();
                let excluded_kept: Vec<&SwarmBranchOutcome> = branch_outcomes
                    .iter()
                    .filter(|b| b.kept && !completed_names.contains(b.agent_name.as_str()))
                    .collect();

                let merge_res = complete_swarm_git_outcome(
                    &config,
                    merge_command,
                    args.max_iterations,
                    &base_overrides,
                    &ctx,
                    &inspector,
                    &repo,
                    &commdir,
                    target_branch.as_deref(),
                    &mergeable_outcomes,
                    args.log_file.as_deref(),
                    &mut log_writer,
                    &usage_tracker,
                );

                if merge_res.is_ok() && !excluded_kept.is_empty() {
                    println!("\nNon-completed worker branches excluded from target merge (preserved for inspection):");
                    for b in excluded_kept {
                        println!(
                            "  - '{}': branch '{}' ({} commit(s))",
                            b.agent_name, b.branch, b.commit_count
                        );
                    }
                }
                merge_res
            } else {
                complete_swarm_git_outcome(
                    &config,
                    merge_command,
                    args.max_iterations,
                    &base_overrides,
                    &ctx,
                    &inspector,
                    &repo,
                    &commdir,
                    None,
                    &branch_outcomes,
                    args.log_file.as_deref(),
                    &mut log_writer,
                    &usage_tracker,
                )
            }
        }
        Err(err) => {
            let all_agents: BTreeSet<String> = git_guard
                .plan()
                .workspaces
                .iter()
                .map(|w| w.agent_name.clone())
                .collect();
            let branch_outcomes = git_guard.finalize_with_skip_auto_commit(&[], &all_agents);
            if branch_outcomes.iter().any(|b| b.kept) {
                print_swarm_git_summary(
                    &repo,
                    &commdir,
                    &branch_outcomes,
                    args.log_file.as_deref(),
                );
            }
            Err(err)
        }
    };

    drop(staged_mcp);

    let token_report = usage_tracker.build_report();
    match outcome {
        Ok(()) => {
            emit_swarm_token_report(&token_report, args.token_report.as_deref())?;
            Ok(())
        }
        Err(err) => {
            if let Err(report_err) =
                emit_swarm_token_report(&token_report, args.token_report.as_deref())
            {
                eprintln!("Warning: failed to emit swarm token usage report: {report_err:#}");
            }
            Err(err)
        }
    }
}

fn emit_swarm_token_report(report: &SwarmTokenReport, report_file: Option<&Path>) -> Result<()> {
    let json = report.to_json_pretty()?;
    println!("\n=== Swarm Token Usage Report ===");
    println!("{json}");
    if let Some(path) = report_file {
        report.write_to_file(path)?;
        println!("Saved token usage report to: {}", path.display());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn complete_swarm_git_outcome(
    config: &Config,
    merge_command: &str,
    max_iterations: usize,
    base_overrides: &InvocationOverrides,
    ctx: &HostContext,
    inspector: &GitWorktreeInspector,
    repo: &GitRepoInfo,
    commdir: &Path,
    target_branch: Option<&str>,
    branch_outcomes: &[SwarmBranchOutcome],
    log_file: Option<&Path>,
    log_writer: &mut SharedDualWriter,
    usage_tracker: &TokenUsageTracker,
) -> Result<()> {
    let Some(target) = target_branch else {
        print_swarm_git_summary(repo, commdir, branch_outcomes, log_file);
        return Ok(());
    };

    let kept: Vec<SwarmBranchOutcome> = branch_outcomes.iter().filter(|b| b.kept).cloned().collect();
    if kept.is_empty() {
        println!("\n=== Swarm Git Branches (base: {}) ===", repo.base_head_short);
        println!("(no new commits were produced by any agent; skipping merge into '{target}')");
        for b in branch_outcomes.iter().filter(|b| !b.kept) {
            println!("\n- '{}': no commits (temporary branch removed)", b.agent_name);
        }
        println!("\nComms log file: {}", commdir.join(COMMS_LOG_FILENAME).display());
        if let Some(log_path) = log_file {
            println!("Saved activity log to: {}", log_path.display());
        }
        return Ok(());
    }

    let branch_label = if kept.len() == 1 { "branch" } else { "branches" };
    let _ = writeln!(
        log_writer,
        "\n[ai swarm] Merging {} agent {} into target branch '{}'...",
        kept.len(),
        branch_label,
        target
    );
    let _ = log_writer.flush();

    let merge_result = merge_swarm_branches(repo, target, &kept, |conflict| {
        let _ = writeln!(
            log_writer,
            "[ai swarm] Merge conflict merging '{}' into '{}' ({} conflicted file(s)); invoking merge agent...",
            conflict.source_branch,
            conflict.target_branch,
            conflict.conflicted_files.len()
        );
        let _ = log_writer.flush();
        let merge_opts = MergeAgentOptions {
            command: merge_command.to_string(),
            conflict: conflict.clone(),
            max_iterations,
            overrides: base_overrides.clone(),
        };
        run_merge_agent_loop_with_log_and_tracker(
            config,
            &merge_opts,
            ctx,
            inspector,
            log_writer,
            Some(usage_tracker),
            |inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
        )
    });

    match merge_result {
        Ok(merge_outcome) => {
            let action = if merge_outcome.branch_created {
                "created"
            } else {
                "updated"
            };
            let _ = writeln!(
                log_writer,
                "[ai swarm] Target branch '{}' {} at {}",
                merge_outcome.target_branch, action, merge_outcome.final_head_short
            );
            let _ = log_writer.flush();
            print_swarm_merge_summary(
                repo,
                commdir,
                &merge_outcome,
                branch_outcomes,
                log_file,
            );
            Ok(())
        }
        Err(err) => {
            print_swarm_git_summary(repo, commdir, branch_outcomes, log_file);
            Err(err).with_context(|| {
                format!(
                    "failed to merge swarm branches into '{target}' (committed agent branches have been preserved)"
                )
            })
        }
    }
}

fn print_swarm_merge_summary(
    repo: &GitRepoInfo,
    commdir: &Path,
    merge_outcome: &SwarmMergeOutcome,
    branch_outcomes: &[SwarmBranchOutcome],
    log_file: Option<&Path>,
) {
    let repo_esc = shell_escape(&repo.repo_root.to_string_lossy());
    let target_esc = shell_escape(&merge_outcome.target_branch);
    let action = if merge_outcome.branch_created {
        "created"
    } else {
        "updated"
    };

    println!(
        "\n=== Swarm Git Merge (target: {}, {}) ===",
        merge_outcome.target_branch, action
    );
    println!(
        "Target branch '{}' is now at {} (was {}).",
        merge_outcome.target_branch,
        merge_outcome.final_head_short,
        merge_outcome.previous_head_short
    );

    for m in &merge_outcome.merged_branches {
        let commit_label = if m.commit_count == 1 {
            "commit"
        } else {
            "commits"
        };
        let method_desc = match &m.method {
            BranchMergeMethod::FastForward => "fast-forward".to_string(),
            BranchMergeMethod::AlreadyUpToDate => "already up to date".to_string(),
            BranchMergeMethod::GitMerge => "merged cleanly".to_string(),
            BranchMergeMethod::AgentResolved {
                conflicted_files,
                iterations_run,
                ..
            } => {
                let iter_label = if *iterations_run == 1 {
                    "iteration"
                } else {
                    "iterations"
                };
                format!(
                    "resolved by merge agent in {} {} (conflicts: {})",
                    iterations_run,
                    iter_label,
                    conflicted_files.join(", ")
                )
            }
        };
        println!(
            "\n- '{}': merged '{}' ({} {}) [{}]",
            m.agent_name, m.branch, m.commit_count, commit_label, method_desc
        );
        if let BranchMergeMethod::AgentResolved { summary, .. } = &m.method {
            if !summary.trim().is_empty() {
                println!("  Merge summary:\n{}", indent_block(summary, "    "));
            }
        }
    }

    if !merge_outcome.deleted_swarm_branches.is_empty() {
        println!(
            "\nCleaned up {} temporary swarm branch(es).",
            merge_outcome.deleted_swarm_branches.len()
        );
    }

    for b in branch_outcomes.iter().filter(|b| !b.kept) {
        println!("\n- '{}': no commits (temporary branch removed)", b.agent_name);
    }

    println!(
        "\nReview: git -C {repo_esc} diff {}..{target_esc}",
        merge_outcome.previous_head_short
    );
    println!("\nComms log file: {}", commdir.join(COMMS_LOG_FILENAME).display());
    if let Some(log_path) = log_file {
        println!("Saved activity log to: {}", log_path.display());
    }
}

fn print_swarm_git_summary(
    repo: &GitRepoInfo,
    commdir: &Path,
    branch_outcomes: &[SwarmBranchOutcome],
    log_file: Option<&Path>,
) {
    let repo_esc = shell_escape(&repo.repo_root.to_string_lossy());
    let kept: Vec<&SwarmBranchOutcome> = branch_outcomes.iter().filter(|b| b.kept).collect();

    println!("\n=== Swarm Git Branches (base: {}) ===", repo.base_head_short);
    if kept.is_empty() {
        println!("(no new commits were produced by any agent)");
    } else {
        for b in &kept {
            let commit_label = if b.commit_count == 1 {
                "commit"
            } else {
                "commits"
            };
            let auto_note = if b.auto_committed_worktree {
                " (included auto-committed worktree edits)"
            } else {
                ""
            };
            println!(
                "\n- '{}': branch '{}' ({} {}){}",
                b.agent_name, b.branch, b.commit_count, commit_label, auto_note
            );
            if !b.commits_oneline.is_empty() {
                println!("{}", indent_block(&b.commits_oneline, "    "));
            }
            if !b.diff_stat.is_empty() {
                println!("\n{}", indent_block(&b.diff_stat, "    "));
            }
            let branch_esc = shell_escape(&b.branch);
            println!(
                "  Review: git -C {repo_esc} diff {}..{branch_esc}",
                repo.base_head_short
            );
            println!("  Merge:  git -C {repo_esc} merge {branch_esc}");
        }
    }

    for b in branch_outcomes.iter().filter(|b| !b.kept) {
        println!("\n- '{}': no commits (temporary branch removed)", b.agent_name);
    }

    println!("\nComms log file: {}", commdir.join(COMMS_LOG_FILENAME).display());
    if let Some(log_path) = log_file {
        println!("Saved activity log to: {}", log_path.display());
    }
}

fn indent_block(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|l| format!("{prefix}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[allow(clippy::too_many_arguments)]
fn finalize_agent_changes(
    cwd: &Path,
    final_worktree: &ai::swarm::git::WorktreeSnapshot,
    head_moved: bool,
    commit_message: &str,
    log_file: Option<&Path>,
    is_interactive: bool,
    no_prompt: bool,
) -> Result<()> {
    if head_moved {
        eprintln!(
            "\nWarning: git HEAD changed during the agent run; review 'git log' carefully before committing."
        );
    }

    if final_worktree.is_git_repo {
        println!("\nWorking tree changes:");
        if final_worktree.has_changes() {
            println!("{}", final_worktree.status_short);
            if !final_worktree.diff_stat.is_empty() {
                println!("\n{}", final_worktree.diff_stat);
            }
        } else {
            println!("(no uncommitted changes detected in '{}')", cwd.display());
        }
    }

    println!("\nPrepared git commit message:");
    println!("----------------------------------------");
    println!("{commit_message}");
    println!("----------------------------------------");

    let saved_msg_path = match &final_worktree.git_dir {
        Some(git_dir) => {
            let path = write_commit_message(git_dir, commit_message)?;
            println!("Saved commit message to: {}", path.display());
            Some(path)
        }
        None => None,
    };

    if let Some(log_path) = log_file {
        println!("Saved activity log to: {}", log_path.display());
    }

    if final_worktree.is_git_repo && final_worktree.has_changes() {
        if let Some(msg_path) = &saved_msg_path {
            if is_interactive && !no_prompt && prompt_for_commit_approval()? {
                let commit_out = stage_and_commit(cwd, msg_path)?;
                if commit_out.is_empty() {
                    println!("Committed changes.");
                } else {
                    println!("{commit_out}");
                }
                return Ok(());
            }

            let cwd_esc = shell_escape(&cwd.to_string_lossy());
            let msg_esc = shell_escape(&msg_path.to_string_lossy());
            println!("\nChanges left in the working tree for your approval.");
            println!("To commit them with the prepared message:");
            println!("  git -C {cwd_esc} add -A -- . && git -C {cwd_esc} commit -F {msg_esc}");
        }
    } else if !final_worktree.is_git_repo {
        println!(
            "\nNote: '{}' is not inside a git repository (or 'git' is not installed); changes remain in the working tree.",
            cwd.display()
        );
    }

    Ok(())
}

fn run_review(args: ReviewArgs) -> Result<()> {
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    if let Some(base) = &args.base {
        if base.trim().is_empty() {
            bail!("--base ref cannot be empty");
        }
    }

    let ctx = HostContext::from_current_env()?;
    let project = load_project(&args.project, &ctx.home)?;
    let review_command = args
        .command
        .as_deref()
        .or(project.coordinator.command.as_deref())
        .unwrap_or(DEFAULT_REVIEW_AGENT)
        .to_string();
    validate_agent_command(&review_command)?;
    let name = match args.name {
        Some(n) => {
            validate_agent_name(&n)?;
            n
        }
        None => project.name,
    };
    let (commdir, _) = resolve_commdir(&project.commdir)?;

    let focus_joined = args.focus.join(" ");
    let focus = if !focus_joined.trim().is_empty() {
        Some(focus_joined)
    } else {
        project.prompt
    };

    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;
    let ctx = ctx.with_workdir(&project.cwd)?;
    let review_tool = ToolName::from_command(&review_command);
    let staged_creds = if review_tool == ToolName::Agy && !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let mut base_overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        docker_container_name: None,
        workdir_access: Some(WorkdirAccess::ReadOnly),
        comms_socket_dir: None,
        extra_mounts: Vec::new(),
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
        ..InvocationOverrides::default()
    };

    let mcp_backend = args
        .backend
        .or_else(|| {
            config
                .commands
                .get(&review_command)
                .and_then(|c| c.backend)
        })
        .unwrap_or(config.backend);
    let mcp_block_local_network = resolve_docker_target(&config, &review_command, &base_overrides)?
        .is_some_and(|t| t.block_local_network);
    let resolved_mcp = resolve_mcp_servers(
        &project.mcp_servers,
        &ctx,
        mcp_backend,
        mcp_block_local_network,
    )?;
    let host_pi_mcp = if review_tool == ToolName::Pi {
        let exclude_names: BTreeSet<String> =
            resolved_mcp.iter().map(|s| s.name.clone()).collect();
        resolve_host_pi_mcp_passthrough(
            &ctx,
            mcp_backend,
            mcp_block_local_network,
            next_mcp_tunnel_port(&resolved_mcp),
            &exclude_names,
        )?
    } else {
        None
    };

    let inspector = GitReviewInspector;
    if args.dry_run {
        let mcp_dry_plan = plan_mcp_forwarding_dry_run_with_pi_host(
            &resolved_mcp,
            host_pi_mcp.as_ref(),
            &ctx,
        );
        mcp_dry_plan.apply_to_overrides(&mut base_overrides);
        let placeholder_sock_dir = allocate_socket_dir_path(&ctx);
        let comms_plan = build_comms_server_plan(
            &config,
            args.backend,
            None,
            &commdir,
            &placeholder_sock_dir,
            &ctx,
        )?;
        let opts = ReviewOptions {
            command: review_command,
            name: name.clone(),
            comms_socket_dir: placeholder_sock_dir,
            focus,
            base_ref: args.base,
            max_iterations: args.max_iterations,
            overrides: base_overrides,
        };
        let invocation = build_first_review_invocation(&config, &opts, &ctx, &inspector)?;
        if !mcp_dry_plan.summary_lines.is_empty() {
            println!("# MCP servers:");
            for line in &mcp_dry_plan.summary_lines {
                println!("#   - {line}");
            }
        }
        println!("# Comms server (logs to {})", commdir.display());
        println!("{}", comms_plan.invocation.format_shell_command());
        println!("\n# Review agent '{}'", name);
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    let mut checked_images: BTreeSet<String> = BTreeSet::new();
    if let Some(target) = resolve_docker_target(&config, &review_command, &base_overrides)? {
        ensure_docker_image_ready_with_pi(
            &target.image,
            target.block_local_network,
            true,
            target.require_pi,
            Some(&config_path),
        )?;
        checked_images.insert(target.image);
    }
    let comms_backend = args.backend.unwrap_or(config.backend);
    if comms_backend == BackendKind::Docker && !checked_images.contains(&config.docker.image) {
        ensure_docker_image_ready_for(&config.docker.image, false, true, Some(&config_path))?;
    }

    let staged_mcp =
        prepare_mcp_forwarding_with_pi_host(&resolved_mcp, host_pi_mcp.as_ref(), &ctx)?;
    if let Some(ref mcp) = staged_mcp {
        mcp.apply_to_overrides(&mut base_overrides);
    }

    let mut log_writer = SharedDualWriter::new(args.log_file.as_deref())?;
    if let Some(ref mcp) = staged_mcp {
        for line in mcp.summary_lines() {
            let _ = writeln!(log_writer, "[ai review]   mcp server: {line}");
        }
    }
    let comms_guard = start_comms_server_with_log(
        &config,
        args.backend,
        None,
        &commdir,
        &ctx,
        Box::new(log_writer.clone()),
    )?;
    let opts = ReviewOptions {
        command: review_command,
        name,
        comms_socket_dir: comms_guard.socket_dir().to_path_buf(),
        focus,
        base_ref: args.base,
        max_iterations: args.max_iterations,
        overrides: base_overrides,
    };

    let result = run_review_loop_with_log(
        &config,
        &opts,
        &ctx,
        &inspector,
        &mut log_writer,
        |inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
    )?;
    drop(comms_guard);
    drop(staged_mcp);

    let report = format_review_report(&result);
    println!("\n{report}");

    if let Some(out_path) = &args.output {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create review output directory '{}'",
                        parent.display()
                    )
                })?;
            }
        }
        fs::write(out_path, report.as_bytes()).with_context(|| {
            format!("failed to write review report to '{}'", out_path.display())
        })?;
        println!("Saved review report to: {}", out_path.display());
    }

    if let Some(log_path) = &args.log_file {
        println!("Saved activity log to: {}", log_path.display());
    }

    Ok(())
}

struct DualWriter {
    stderr: io::Stderr,
    file: Option<fs::File>,
}

impl DualWriter {
    fn new(log_file: Option<&Path>) -> Result<Self> {
        let file = match log_file {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("failed to create log directory '{}'", parent.display())
                        })?;
                    }
                }
                let f = fs::File::create(path).with_context(|| {
                    format!("failed to create agent log file '{}'", path.display())
                })?;
                Some(f)
            }
            None => None,
        };
        Ok(Self {
            stderr: io::stderr(),
            file,
        })
    }
}

impl Write for DualWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stderr.write_all(buf)?;
        if let Some(file) = &mut self.file {
            file.write_all(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stderr.flush()?;
        if let Some(file) = &mut self.file {
            file.flush()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SharedDualWriter {
    inner: Arc<Mutex<DualWriter>>,
}

impl SharedDualWriter {
    fn new(log_file: Option<&Path>) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Mutex::new(DualWriter::new(log_file)?)),
        })
    }
}

impl Write for SharedDualWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.flush()
    }
}

fn prompt_for_commit_approval() -> Result<bool> {
    print!("\nApprove and commit these changes? [y/N]: ");
    io::stdout().flush()?;
    let mut input = String::new();
    let bytes = io::stdin().read_line(&mut input)?;
    if bytes == 0 {
        return Ok(false);
    }
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Build(args) => run_image_build(args.ubuntu.as_deref(), false, args.dry_run),
        Commands::Rebuild(args) => run_image_build(args.ubuntu.as_deref(), true, args.dry_run),
        Commands::Isolate(args) => run_isolate(args),
        Commands::Agent(args) => run_agent(args),
        Commands::Project(args) => run_project(args),
        Commands::Swarm(args) => run_swarm(args),
        Commands::Review(args) => run_review(args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn parses_isolate_dir_and_command_with_hyphenated_subcommand_args() {
        let cli = Cli::try_parse_from([
            "ai",
            "isolate",
            "/tmp/proj",
            "agy",
            "--help",
            "-p",
            "hello",
        ])
        .unwrap();
        let Commands::Isolate(iso) = cli.command else {
            panic!("expected isolate subcommand");
        };
        assert_eq!(iso.dir, Some(PathBuf::from("/tmp/proj")));
        let Some(ExternalCommand::Run(args)) = iso.command else {
            panic!("expected external command");
        };
        assert_eq!(args, vec!["agy", "--help", "-p", "hello"]);
    }

    #[test]
    fn parses_build_and_rebuild_subcommands() {
        let cli = Cli::try_parse_from(["ai", "build"]).unwrap();
        let Commands::Build(b) = cli.command else {
            panic!("expected build subcommand");
        };
        assert!(b.ubuntu.is_none());
        assert!(!b.dry_run);

        let cli = Cli::try_parse_from(["ai", "build", "--ubuntu", "24.04", "--dry-run"]).unwrap();
        let Commands::Build(b) = cli.command else {
            panic!("expected build subcommand");
        };
        assert_eq!(b.ubuntu.as_deref(), Some("24.04"));
        assert!(b.dry_run);

        let cli = Cli::try_parse_from(["ai", "rebuild", "--ubuntu", "22.04"]).unwrap();
        let Commands::Rebuild(r) = cli.command else {
            panic!("expected rebuild subcommand");
        };
        assert_eq!(r.ubuntu.as_deref(), Some("22.04"));
        assert!(!r.dry_run);
    }

    #[test]
    fn parses_isolate_flags_before_dir_and_command() {
        let cli = Cli::try_parse_from([
            "ai",
            "isolate",
            "--dry-run",
            "--backend",
            "bwrap",
            ".",
            "agy",
            "--version",
            "--dry-run",
            "--ubuntu",
            "22.04",
            "-c",
            "foo",
        ])
        .unwrap();
        let Commands::Isolate(iso) = cli.command else {
            panic!("expected isolate subcommand");
        };
        assert!(iso.dry_run);
        assert!(iso.config.is_none());
        assert_eq!(iso.backend, Some(BackendKind::Bwrap));
        assert_eq!(iso.dir, Some(PathBuf::from(".")));
        let Some(ExternalCommand::Run(args)) = iso.command else {
            panic!("expected external command");
        };
        assert_eq!(
            args,
            vec![
                "agy",
                "--version",
                "--dry-run",
                "--ubuntu",
                "22.04",
                "-c",
                "foo"
            ]
        );

        // `--ubuntu` is no longer an isolate option (it moved to `build` / `rebuild`).
        assert!(Cli::try_parse_from(["ai", "isolate", "--ubuntu", "24.04", ".", "bash"]).is_err());
    }

    #[test]
    fn parses_isolate_list_without_dir_or_command() {
        let cli = Cli::try_parse_from(["ai", "isolate", "--list"]).unwrap();
        let Commands::Isolate(iso) = cli.command else {
            panic!("expected isolate subcommand");
        };
        assert!(iso.list);
        assert!(iso.dir.is_none());
        assert!(iso.command.is_none());
    }

    #[test]
    fn parses_project_new_subcommand() {
        assert!(Cli::try_parse_from(["ai", "project", "new"]).is_err());

        let cli = Cli::try_parse_from(["ai", "project", "new", "project.yaml"]).unwrap();
        let Commands::Project(ProjectArgs {
            command: ProjectCommands::New(new_args),
        }) = cli.command
        else {
            panic!("expected project new subcommand");
        };
        assert_eq!(new_args.path, PathBuf::from("project.yaml"));
        assert!(new_args.cwd.is_none());
        assert!(new_args.commdir.is_none());
        assert!(new_args.name.is_none());
        assert!(new_args.branch.is_none());
        assert!(new_args.prompt.is_none());
        assert!(!new_args.force);

        let cli = Cli::try_parse_from([
            "ai",
            "project",
            "new",
            "--cwd",
            "/tmp/repo",
            "--commdir",
            "/tmp/comms",
            "--name",
            "coder-1",
            "--branch",
            "feature/widgets",
            "--prompt",
            "build feature X",
            "--force",
            "my-project.yaml",
        ])
        .unwrap();
        let Commands::Project(ProjectArgs {
            command: ProjectCommands::New(new_args),
        }) = cli.command
        else {
            panic!("expected project new subcommand");
        };
        assert_eq!(new_args.path, PathBuf::from("my-project.yaml"));
        assert_eq!(new_args.cwd.as_deref(), Some("/tmp/repo"));
        assert_eq!(new_args.commdir.as_deref(), Some("/tmp/comms"));
        assert_eq!(new_args.name.as_deref(), Some("coder-1"));
        assert_eq!(new_args.branch.as_deref(), Some("feature/widgets"));
        assert_eq!(new_args.prompt.as_deref(), Some("build feature X"));
        assert!(new_args.force);
    }

    #[test]
    fn parses_agent_dir_prompt_and_options() {
        let cli = Cli::try_parse_from(["ai", "agent", ".", "fix", "the", "bug"]).unwrap();
        let Commands::Agent(agent) = cli.command else {
            panic!("expected agent subcommand");
        };
        assert_eq!(agent.dir, PathBuf::from("."));
        assert_eq!(agent.command, DEFAULT_AGENT_COMMAND);
        assert_eq!(agent.prompt, vec!["fix", "the", "bug"]);
        assert_eq!(agent.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert!(!agent.dry_run);
        assert!(!agent.no_prompt);
        assert!(!agent.readonly);
        assert!(agent.log_file.is_none());

        let cli = Cli::try_parse_from([
            "ai",
            "agent",
            "--dry-run",
            "--backend",
            "bwrap",
            "--max-iterations",
            "3",
            "--no-prompt",
            "--readonly",
            "--command",
            "agy",
            "--log-file",
            "/tmp/agent.log",
            "/tmp/repo",
            "inspect",
            "tests",
        ])
        .unwrap();
        let Commands::Agent(agent) = cli.command else {
            panic!("expected agent subcommand");
        };
        assert!(agent.dry_run);
        assert!(agent.no_prompt);
        assert!(agent.readonly);
        assert_eq!(agent.backend, Some(BackendKind::Bwrap));
        assert_eq!(agent.max_iterations, 3);
        assert_eq!(agent.command, "agy");
        assert_eq!(agent.log_file, Some(PathBuf::from("/tmp/agent.log")));
        assert_eq!(agent.dir, PathBuf::from("/tmp/repo"));
        assert_eq!(agent.prompt, vec!["inspect", "tests"]);

        assert!(Cli::try_parse_from(["ai", "agent"]).is_err());
        assert!(Cli::try_parse_from(["ai", "agent", "."]).is_err());
    }

    #[test]
    fn parses_swarm_project_optional_command_and_optional_prompt() {
        let cli = Cli::try_parse_from(["ai", "swarm", "project.yaml"]).unwrap();
        let Commands::Swarm(swarm) = cli.command else {
            panic!("expected swarm subcommand");
        };
        assert_eq!(swarm.project, PathBuf::from("project.yaml"));
        assert!(swarm.command.is_none());
        assert!(swarm.prompt.is_empty());
        assert!(swarm.name.is_none());
        assert!(swarm.branch.is_none());
        assert!(swarm.token_report.is_none());
        assert_eq!(swarm.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert!(swarm.coordinator_max_iterations.is_none());
        assert!(!swarm.dry_run);
        assert!(!swarm.no_prompt);

        let cli = Cli::try_parse_from(["ai", "swarm", "project.yaml", "agy"]).unwrap();
        let Commands::Swarm(swarm) = cli.command else {
            panic!("expected swarm subcommand");
        };
        assert_eq!(swarm.project, PathBuf::from("project.yaml"));
        assert_eq!(swarm.command.as_deref(), Some("agy"));
        assert!(swarm.prompt.is_empty());

        let cli = Cli::try_parse_from([
            "ai",
            "swarm",
            "--dry-run",
            "--backend",
            "bwrap",
            "--max-iterations",
            "4",
            "--coordinator-max-iterations",
            "12",
            "--no-prompt",
            "--log-file",
            "/tmp/swarm.log",
            "--token-report",
            "/tmp/tokens.json",
            "--name",
            "worker_a",
            "--branch",
            "feature/swarm-out",
            "my-proj.yaml",
            "agy",
            "fix",
            "the",
            "bug",
        ])
        .unwrap();
        let Commands::Swarm(swarm) = cli.command else {
            panic!("expected swarm subcommand");
        };
        assert!(swarm.dry_run);
        assert!(swarm.no_prompt);
        assert_eq!(swarm.log_file, Some(PathBuf::from("/tmp/swarm.log")));
        assert_eq!(swarm.token_report, Some(PathBuf::from("/tmp/tokens.json")));
        assert_eq!(swarm.backend, Some(BackendKind::Bwrap));
        assert_eq!(swarm.max_iterations, 4);
        assert_eq!(swarm.coordinator_max_iterations, Some(12));
        assert_eq!(swarm.name.as_deref(), Some("worker_a"));
        assert_eq!(swarm.branch.as_deref(), Some("feature/swarm-out"));
        assert_eq!(swarm.project, PathBuf::from("my-proj.yaml"));
        assert_eq!(swarm.command.as_deref(), Some("agy"));
        assert_eq!(swarm.prompt, vec!["fix", "the", "bug"]);

        // `--ubuntu` is no longer a swarm option (it moved to `build` / `rebuild`).
        assert!(
            Cli::try_parse_from(["ai", "swarm", "--ubuntu", "24.04", "project.yaml", "agy"])
                .is_err()
        );
    }

    #[test]
    fn swarm_requires_project() {
        assert!(Cli::try_parse_from(["ai", "swarm"]).is_err());
    }

    #[test]
    fn parses_help_and_version_flags() {
        let err_h = Cli::try_parse_from(["ai", "--help"]).unwrap_err();
        assert_eq!(err_h.kind(), ErrorKind::DisplayHelp);
        let err_v = Cli::try_parse_from(["ai", "--version"]).unwrap_err();
        assert_eq!(err_v.kind(), ErrorKind::DisplayVersion);
        let err_build_h = Cli::try_parse_from(["ai", "build", "--help"]).unwrap_err();
        assert_eq!(err_build_h.kind(), ErrorKind::DisplayHelp);
        let err_rebuild_h = Cli::try_parse_from(["ai", "rebuild", "--help"]).unwrap_err();
        assert_eq!(err_rebuild_h.kind(), ErrorKind::DisplayHelp);
        let err_sub_h = Cli::try_parse_from(["ai", "isolate", "--help"]).unwrap_err();
        assert_eq!(err_sub_h.kind(), ErrorKind::DisplayHelp);
        let err_proj_h = Cli::try_parse_from(["ai", "project", "--help"]).unwrap_err();
        assert_eq!(err_proj_h.kind(), ErrorKind::DisplayHelp);
        let err_proj_new_h = Cli::try_parse_from(["ai", "project", "new", "--help"]).unwrap_err();
        assert_eq!(err_proj_new_h.kind(), ErrorKind::DisplayHelp);
        let err_agent_h = Cli::try_parse_from(["ai", "agent", "--help"]).unwrap_err();
        assert_eq!(err_agent_h.kind(), ErrorKind::DisplayHelp);
        let err_swarm_h = Cli::try_parse_from(["ai", "swarm", "--help"]).unwrap_err();
        assert_eq!(err_swarm_h.kind(), ErrorKind::DisplayHelp);
        let err_review_h = Cli::try_parse_from(["ai", "review", "--help"]).unwrap_err();
        assert_eq!(err_review_h.kind(), ErrorKind::DisplayHelp);
    }

    #[test]
    fn parses_review_subcommand_with_and_without_focus() {
        let cli = Cli::try_parse_from(["ai", "review", "project.yaml"]).unwrap();
        let Commands::Review(rev) = cli.command else {
            panic!("expected review subcommand");
        };
        assert_eq!(rev.project, PathBuf::from("project.yaml"));
        assert!(rev.name.is_none());
        assert!(rev.command.is_none());
        assert!(rev.focus.is_empty());
        assert!(rev.base.is_none());
        assert!(rev.output.is_none());
        assert!(rev.log_file.is_none());
        assert_eq!(rev.max_iterations, DEFAULT_REVIEW_MAX_ITERATIONS);
        assert!(!rev.dry_run);

        let cli = Cli::try_parse_from([
            "ai",
            "review",
            "--dry-run",
            "--backend",
            "bwrap",
            "--base",
            "main",
            "--max-iterations",
            "2",
            "--output",
            "/tmp/review.md",
            "--log-file",
            "/tmp/review.log",
            "--name",
            "sec_reviewer",
            "--command",
            "pi",
            "my-proj.yaml",
            "check",
            "error",
            "handling",
        ])
        .unwrap();
        let Commands::Review(rev) = cli.command else {
            panic!("expected review subcommand");
        };
        assert!(rev.dry_run);
        assert_eq!(rev.backend, Some(BackendKind::Bwrap));
        assert_eq!(rev.base.as_deref(), Some("main"));
        assert_eq!(rev.max_iterations, 2);
        assert_eq!(rev.output, Some(PathBuf::from("/tmp/review.md")));
        assert_eq!(rev.log_file, Some(PathBuf::from("/tmp/review.log")));
        assert_eq!(rev.name.as_deref(), Some("sec_reviewer"));
        assert_eq!(rev.command.as_deref(), Some("pi"));
        assert_eq!(rev.project, PathBuf::from("my-proj.yaml"));
        assert_eq!(rev.focus, vec!["check", "error", "handling"]);

        assert!(Cli::try_parse_from(["ai", "review"]).is_err());
    }
}
