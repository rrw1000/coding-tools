use ai::swarm::coordinator::{
    build_first_coordinator_invocation, format_swarm_limits_summary,
    run_coordinated_swarm_with_log_and_tracker, CoordinatedSwarmOptions, ManagedAgentState,
};
use ai::swarm::git::{
    collect_swarm_project_history, commit_swarm_project_yaml, create_reswarm_branch_in_repo,
    ensure_git_repository, init_reswarm_dest_repo, merge_swarm_branches, resolve_git_commit,
    stage_and_commit, validate_branch_name, write_commit_message, BranchMergeMethod, GitRepoInfo,
    GitReviewInspector, GitWorktreeInspector, SwarmBranchOutcome, SwarmGitGuard, SwarmGitPlan,
    SwarmMergeOutcome, SwarmProjectCommitOutcome, SWARM_PROJECT_REL_PATH,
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
use ai::console::{should_use_color, ConsoleLogger, LogSource};
use ai::isolate::config::{
    apply_project_config_in_dir, default_config_path, ensure_default_config,
    format_config_guidance, format_mount_instructions, format_port_forward_stanza, load_config,
    BackendKind, Config, ConfigTarget, ToolName, WorkdirAccess,
};
use ai::isolate::credentials::stage_agy_host_credentials;
use ai::isolate::image::{
    ensure_docker_image_ready_for, ensure_docker_image_ready_with_pi, run_image_build,
};
use ai::isolate::pi_settings::{plan_pi_settings_dry_run, prepare_pi_settings};
use ai::isolate::port_forward::{
    plan_host_port_forwarding_dry_run, prepare_host_port_forwarding,
};
use ai::isolate::runner::{
    build_invocation, resolve_commdir, resolve_docker_target, resolve_forward_host_ports,
    shell_escape, HostContext, InvocationOverrides,
};
use ai::mcp::{
    next_mcp_tunnel_port, plan_mcp_forwarding_dry_run_with_pi_host,
    prepare_mcp_forwarding_with_pi_host, resolve_host_pi_mcp_passthrough, resolve_mcp_servers,
    MCP_TUNNEL_BASE_PORT,
};
use ai::project::{
    create_project_file, load_project, load_project_from_str, resolve_project_file_for_create,
    resolve_project_file_in_dir, NewProjectOptions, ResolvedAgentInstance, ResolvedProject,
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

    /// Manage `swarm.yaml` project files (cwd, commdir, agent name, and prompt)
    Project(ProjectArgs),

    /// Run a swarm of one or more autonomous AI coding agents inside isolated containers
    Swarm(SwarmArgs),

    /// Replay historical `.swarm/swarm.yaml` commits from git history to recreate software
    Reswarm(ReswarmArgs),

    /// Run an AI code review for style, logic, and security issues inside a read-only isolated container
    Review(ReviewArgs),

    /// Inspect isolate configuration file location and default tool stanzas
    Config(ConfigArgs),
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommands,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommands {
    /// Print the default `commands:` YAML stanza for a tool (shell, agy, or pi) so you can paste it into your config file
    Show(ConfigShowArgs),

    /// Print the path to the isolate configuration file
    File,

    /// Print format guidance for `isolate.yaml` and per-directory `coding_tools.yaml`
    Format,

    /// Print instructions and a YAML stanza for mounting a host directory inside the container(s)
    Mount(ConfigMountArgs),

    /// Print a YAML stanza for forwarding a TCP port from the container to the host
    Port(ConfigPortArgs),
}

#[derive(Debug, Args)]
pub struct ConfigShowArgs {
    /// Tool stanza to display (shell, agy, or pi)
    #[arg(value_enum, value_name = "TGT")]
    pub target: ConfigTarget,
}

#[derive(Debug, Args)]
pub struct ConfigMountArgs {
    /// Host directory to mount
    #[arg(value_name = "HOST_DIR")]
    pub host_dir: String,

    /// Target directory path inside the container
    #[arg(value_name = "CONTAINER_DIR")]
    pub container_dir: String,
}

#[derive(Debug, Args)]
pub struct ConfigPortArgs {
    /// TCP port number (1-65535) to forward from container localhost to host localhost
    #[arg(value_name = "PORT")]
    pub port: u16,
}

#[derive(Debug, Args)]
pub struct ProjectArgs {
    #[command(subcommand)]
    pub command: ProjectCommands,
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommands {
    /// Create a new default `swarm.yaml` file in a directory
    New(ProjectNewArgs),
}

#[derive(Debug, Args)]
pub struct ProjectNewArgs {
    /// Target working directory to write into `swarm.yaml` (default: .)
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,

    /// Shared inter-agent communication directory to write into `swarm.yaml` (default: ./comms)
    #[arg(long, value_name = "DIR")]
    pub commdir: Option<String>,

    /// Agent name to write into `swarm.yaml` (default: derived from directory name)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Target git branch to write into `swarm.yaml` (default: main)
    #[arg(long, value_name = "BRANCH")]
    pub branch: Option<String>,

    /// Initial prompt text to write into `swarm.yaml`
    #[arg(long, value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Overwrite `swarm.yaml` if it already exists in DIR
    #[arg(short, long)]
    pub force: bool,

    /// Directory in which to create `swarm.yaml`
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,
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

    /// Directory containing `swarm.yaml`
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Git branch to commit `.swarm/swarm.yaml` onto and merge completed swarm work into (created from HEAD if it does not exist)
    #[arg(value_name = "BRANCH")]
    pub branch: String,

    /// Optional agent command override (defaults to per-agent command in `swarm.yaml`, or 'agy'; supported: 'agy', 'pi')
    #[arg(value_name = "COMMAND")]
    pub command: Option<String>,

    /// Optional task prompt overriding the shared prompt defined in `swarm.yaml`
    #[arg(value_name = "PROMPT", num_args = 0..)]
    pub prompt: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ReswarmArgs {
    /// Path to configuration YAML file (default: ~/.config/ai/isolate.yaml)
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override the container backend (docker or bwrap)
    #[arg(long, value_enum)]
    pub backend: Option<BackendKind>,

    /// Print the historical `.swarm/swarm.yaml` replay plan without modifying git or running containers
    #[arg(long)]
    pub dry_run: bool,

    /// Source git repository containing `.swarm/swarm.yaml` history (default: .)
    #[arg(long, default_value = ".", value_name = "DIR")]
    pub source: PathBuf,

    /// Git ref/branch in the source repository whose `.swarm/swarm.yaml` history to replay (default: HEAD)
    #[arg(long, default_value = "HEAD", value_name = "REF")]
    pub from: String,

    /// Git commit/ref to start the recreated branch from (default: parent of the first `.swarm/swarm.yaml` commit, or an empty initial commit)
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,

    /// Optional directory to initialize as a fresh git repository and recreate the software into
    #[arg(long, value_name = "DIR")]
    pub dest: Option<PathBuf>,

    /// Optional directory for inter-agent comms logs during replay (defaults to a temporary directory outside the repo)
    #[arg(long, value_name = "DIR")]
    pub commdir: Option<PathBuf>,

    /// Optional agent command override applied to all replayed swarms ('agy' or 'pi')
    #[arg(long, value_name = "COMMAND")]
    pub command: Option<String>,

    /// Maximum number of autonomous iterations per worker agent before stopping
    #[arg(long, default_value_t = DEFAULT_MAX_ITERATIONS, value_name = "N")]
    pub max_iterations: usize,

    /// Maximum number of coordinator turns before stopping (default: coordinator.max_iterations or 20)
    #[arg(long, value_name = "N")]
    pub coordinator_max_iterations: Option<usize>,

    /// Skip interactive prompts
    #[arg(long)]
    pub no_prompt: bool,

    /// Also write the combined replay activity log to a file
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Also write the combined JSON token usage report to a file when reswarm terminates
    #[arg(long, value_name = "PATH")]
    pub token_report: Option<PathBuf>,

    /// Target git branch to create and merge recreated swarm steps into
    #[arg(value_name = "BRANCH")]
    pub branch: String,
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

    /// Directory containing `swarm.yaml`
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Optional review instructions/focus overriding the prompt defined in `swarm.yaml`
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
    let config = apply_project_config_in_dir(config, &ctx.cwd)?;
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

    let forward_ports = resolve_forward_host_ports(&config, cmd_name, &overrides)?;
    let pi_perms = (tool == ToolName::Pi).then(|| config.effective_pi_permissions(cmd_name));

    if args.dry_run {
        let port_dry_plan = plan_host_port_forwarding_dry_run(&forward_ports, &ctx)?;
        port_dry_plan.apply_to_overrides(&mut overrides);
        if let Some(ref perms) = pi_perms {
            let pi_dry_plan = plan_pi_settings_dry_run(perms, &ctx);
            pi_dry_plan.apply_to_overrides(&mut overrides);
        }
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

    let staged_ports = prepare_host_port_forwarding(&forward_ports, &ctx)?;
    if let Some(ref ports) = staged_ports {
        ports.apply_to_overrides(&mut overrides);
    }

    let staged_pi_settings = match pi_perms {
        Some(ref perms) => Some(prepare_pi_settings(perms, &ctx)?),
        None => None,
    };
    if let Some(ref pi_settings) = staged_pi_settings {
        pi_settings.apply_to_overrides(&mut overrides);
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
        || staged_ports.is_some()
        || staged_pi_settings.is_some()
    {
        let code = invocation.run_interactive()?;
        drop(staged_mcp);
        drop(staged_pi_settings);
        drop(staged_ports);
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
            let path = resolve_project_file_for_create(&new_args.dir)?;
            let created = create_project_file(&NewProjectOptions {
                path,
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

    let forward_ports = resolve_forward_host_ports(&config, &args.command, &overrides)?;
    let pi_perms = (tool == ToolName::Pi).then(|| config.effective_pi_permissions(&args.command));

    let inspector = GitWorktreeInspector;
    if args.dry_run {
        let port_dry_plan = plan_host_port_forwarding_dry_run(&forward_ports, &ctx)?;
        port_dry_plan.apply_to_overrides(&mut overrides);
        if let Some(ref perms) = pi_perms {
            let pi_dry_plan = plan_pi_settings_dry_run(perms, &ctx);
            pi_dry_plan.apply_to_overrides(&mut overrides);
        }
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

    let staged_ports = prepare_host_port_forwarding(&forward_ports, &ctx)?;
    if let Some(ref ports) = staged_ports {
        ports.apply_to_overrides(&mut overrides);
    }

    let staged_pi_settings = match pi_perms {
        Some(ref perms) => Some(prepare_pi_settings(perms, &ctx)?),
        None => None,
    };
    if let Some(ref pi_settings) = staged_pi_settings {
        pi_settings.apply_to_overrides(&mut overrides);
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

    let mut log_writer = ConsoleLogger::new(args.log_file.as_deref(), should_use_color())?;
    let err_logger = log_writer.clone();
    let result = run_agent_loop_with_log(
        &config,
        &opts,
        &ctx,
        &inspector,
        &mut log_writer,
        |inv, on_line| {
            let mut err_sink = err_logger.writer_for_source(LogSource::Agent("agent".to_string()));
            inv.run_capturing_output_with_cbs(
                |line| on_line(line),
                |err_line| {
                    if !err_line.trim().is_empty() {
                        let _ = writeln!(err_sink, "[ai agent]   [stderr] {err_line}");
                        let _ = err_sink.flush();
                    }
                },
            )
        },
    )?;
    drop(staged_mcp);
    drop(staged_pi_settings);
    drop(staged_ports);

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

struct SwarmExecutionParams<'a> {
    config: &'a Config,
    config_path: &'a Path,
    backend: Option<BackendKind>,
    dry_run: bool,
    max_iterations: usize,
    coordinator_max_iterations: Option<usize>,
    log_file: Option<&'a Path>,
    project: &'a ResolvedProject,
    raw_project_yaml: &'a str,
    target_branch: &'a str,
    project_commit_message: Option<String>,
    cli_command: Option<&'a str>,
    cli_prompt: Option<&'a str>,
    cli_name: Option<&'a str>,
    host_ctx: &'a HostContext,
    log_writer: Option<&'a mut ConsoleLogger>,
    usage_tracker: &'a TokenUsageTracker,
}

fn execute_swarm_run(params: SwarmExecutionParams<'_>) -> Result<()> {
    let SwarmExecutionParams {
        config,
        config_path,
        backend,
        dry_run,
        max_iterations,
        coordinator_max_iterations,
        log_file,
        project,
        raw_project_yaml,
        target_branch,
        project_commit_message,
        cli_command,
        cli_prompt,
        cli_name,
        host_ctx,
        log_writer,
        usage_tracker,
    } = params;

    validate_branch_name(target_branch)?;
    let spec = project.resolve_swarm_spec(
        cli_command,
        cli_prompt,
        cli_name,
        max_iterations,
        coordinator_max_iterations,
    )?;
    let (commdir, _) = resolve_commdir(&project.commdir)?;
    let ctx = host_ctx.clone().with_workdir(&project.cwd)?;
    // Swarms coordinate via per-agent git worktrees/branches sharing `.git`; require a git repo.
    let repo = ensure_git_repository(&ctx.cwd)?;

    let merge_command = cli_command.unwrap_or(spec.coordinator.command.as_str());
    let swarm_uses_tool = |target_tool: ToolName| {
        ToolName::from_command(&spec.coordinator.command) == target_tool
            || spec
                .roles
                .iter()
                .any(|r| ToolName::from_command(&r.command) == target_tool)
            || ToolName::from_command(merge_command) == target_tool
    };
    let uses_pi = swarm_uses_tool(ToolName::Pi);
    let needs_agy_creds = !dry_run && swarm_uses_tool(ToolName::Agy);
    let staged_creds = if needs_agy_creds {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let mut base_overrides = InvocationOverrides {
        backend,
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

    let mcp_backend = backend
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
        if let Some(target) = resolve_docker_target(config, cmd, &base_overrides)? {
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

    let mut forward_ports = Vec::new();
    for cmd in std::iter::once(spec.coordinator.command.as_str())
        .chain(spec.roles.iter().map(|r| r.command.as_str()))
        .chain(std::iter::once(merge_command))
    {
        for port in resolve_forward_host_ports(config, cmd, &base_overrides)? {
            if !forward_ports.contains(&port) {
                forward_ports.push(port);
            }
        }
    }
    let pi_perms = uses_pi.then(|| config.effective_pi_permissions("pi"));

    let inspector = GitWorktreeInspector;

    if dry_run {
        let port_dry_plan = plan_host_port_forwarding_dry_run(&forward_ports, &ctx)?;
        port_dry_plan.apply_to_overrides(&mut base_overrides);
        let pi_dry_plan = pi_perms.as_ref().map(|perms| {
            let plan = plan_pi_settings_dry_run(perms, &ctx);
            plan.apply_to_overrides(&mut base_overrides);
            plan
        });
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
            .with_target_branch(Some(target_branch.to_string()));
        let placeholder_sock_dir = allocate_socket_dir_path(&ctx);
        let comms_plan = build_comms_server_plan(
            config,
            backend,
            None,
            &commdir,
            &placeholder_sock_dir,
            &ctx,
        )?;
        let base_desc = match &git_plan.repo.base_branch {
            Some(b) => format!("{} ({})", git_plan.repo.base_head_short, b),
            None => git_plan.repo.base_head_short.clone(),
        };
        println!(
            "# Swarm git repo: {} (base: {}, target branch: {})",
            git_plan.repo.repo_root.display(),
            base_desc,
            target_branch
        );
        println!(
            "# Swarm project commit: {} -> {} on branch '{}'",
            project.path.display(),
            SWARM_PROJECT_REL_PATH,
            target_branch
        );
        println!("# Swarm limits: {}", format_swarm_limits_summary(&spec));
        if let Some(summary) = port_dry_plan.summary_line() {
            println!("# Forwarded host ports: {summary}");
        }
        if let Some(ref pi_plan) = pi_dry_plan {
            println!("# Pi permissions: {}", pi_plan.summary);
        }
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
            build_first_coordinator_invocation(config, &coord_opts, &git_plan, &ctx)?;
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
            let invocation = build_first_invocation(config, &opts, &agent_ctx, &inspector)?;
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
    commands_to_check.push(merge_command);
    for cmd in commands_to_check {
        if let Some(target) = resolve_docker_target(config, cmd, &base_overrides)? {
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
                    Some(config_path),
                )?;
                checked_images.insert(target.image);
            }
        }
    }
    let comms_backend = backend.unwrap_or(config.backend);
    if comms_backend == BackendKind::Docker && !checked_images.contains(&config.docker.image) {
        ensure_docker_image_ready_for(&config.docker.image, false, true, Some(config_path))?;
    }

    let staged_ports = prepare_host_port_forwarding(&forward_ports, &ctx)?;
    if let Some(ref ports) = staged_ports {
        ports.apply_to_overrides(&mut base_overrides);
    }

    let staged_pi_settings = match pi_perms {
        Some(ref perms) => Some(prepare_pi_settings(perms, &ctx)?),
        None => None,
    };
    if let Some(ref pi_settings) = staged_pi_settings {
        pi_settings.apply_to_overrides(&mut base_overrides);
    }

    let staged_mcp =
        prepare_mcp_forwarding_with_pi_host(&resolved_mcp, host_pi_mcp.as_ref(), &ctx)?;
    if let Some(ref mcp) = staged_mcp {
        mcp.apply_to_overrides(&mut base_overrides);
    }

    // First action on the target branch: copy swarm.yaml verbatim to `.swarm/swarm.yaml`
    // and commit it on `target_branch` so swarm workers branch from it and `.swarm/swarm.yaml`
    // history can later be replayed with `ai reswarm`.
    let project_commit = commit_swarm_project_yaml(
        &repo,
        target_branch,
        raw_project_yaml,
        project_commit_message.as_deref(),
    )?;
    let swarm_repo = repo.with_base_head(
        project_commit.commit_sha.clone(),
        project_commit.commit_short.clone(),
    );

    let mut owned_logger;
    let log_writer: &mut ConsoleLogger = match log_writer {
        Some(existing) => existing,
        None => {
            owned_logger = ConsoleLogger::new(log_file, should_use_color())?;
            &mut owned_logger
        }
    };

    let mut git_guard =
        SwarmGitGuard::create_dynamic(swarm_repo.clone(), Some(target_branch.to_string()))?;
    let comms_guard = start_comms_server_with_log(
        config,
        backend,
        None,
        &commdir,
        &ctx,
        Box::new(log_writer.writer_for_source(LogSource::Comms)),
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
    if let Some(summary) = staged_ports.as_ref().and_then(|p| p.summary_line()) {
        let _ = writeln!(log_writer, "[ai swarm]   forwarded host ports: {summary}");
    }
    if let Some(ref pi_settings) = staged_pi_settings {
        let _ = writeln!(
            log_writer,
            "[ai swarm]   pi permissions: {}",
            pi_settings.summary()
        );
    }
    if let Some(ref mcp) = staged_mcp {
        for line in mcp.summary_lines() {
            let _ = writeln!(log_writer, "[ai swarm]   mcp server: {line}");
        }
    }
    let _ = writeln!(
        log_writer,
        "[ai swarm]   git repository: {} (base: {})",
        swarm_repo.repo_root.display(),
        swarm_repo.base_head_short
    );
    let _ = writeln!(log_writer, "[ai swarm]   target branch: {target_branch}");
    if project_commit.committed {
        let branch_kind = if project_commit.branch_created {
            "new branch"
        } else {
            "existing branch"
        };
        let _ = writeln!(
            log_writer,
            "[ai swarm]   committed {} onto {} '{}' ({}, from {})",
            SWARM_PROJECT_REL_PATH,
            branch_kind,
            project_commit.branch,
            project_commit.commit_short,
            project_commit.previous_head_short
        );
    } else {
        let _ = writeln!(
            log_writer,
            "[ai swarm]   {} already up to date on branch '{}' ({})",
            SWARM_PROJECT_REL_PATH, project_commit.branch, project_commit.commit_short
        );
    }
    if repo.initially_dirty {
        let _ = writeln!(
            log_writer,
            "[ai swarm]   note: host working tree has uncommitted changes; agent worktrees branch from {} ({})",
            target_branch,
            swarm_repo.base_head_short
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

    let runner_log = log_writer.clone();
    let run_result = run_coordinated_swarm_with_log_and_tracker(
        config,
        &coord_opts,
        &ctx,
        &mut git_guard,
        &inspector,
        log_writer,
        usage_tracker,
        |agent_name, inv, cancel, on_line| {
            let mut err_sink =
                runner_log.writer_for_source(LogSource::Agent(agent_name.to_string()));
            let prefix = format!("[ai swarm:{agent_name}]");
            inv.run_capturing_output_cancellable_with_cbs(
                cancel,
                |line| on_line(line),
                |err_line| {
                    if !err_line.trim().is_empty() {
                        let _ = writeln!(err_sink, "{prefix}   [stderr] {err_line}");
                        let _ = err_sink.flush();
                    }
                },
            )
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
                config,
                merge_command,
                max_iterations,
                &base_overrides,
                &ctx,
                &inspector,
                &swarm_repo,
                &commdir,
                target_branch,
                &project_commit,
                &mergeable_outcomes,
                log_file,
                log_writer,
                usage_tracker,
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
                    &swarm_repo,
                    &commdir,
                    &branch_outcomes,
                    log_file,
                );
            }
            Err(err)
        }
    };

    drop(staged_mcp);
    drop(staged_pi_settings);
    drop(staged_ports);
    outcome
}

fn run_swarm(args: SwarmArgs) -> Result<()> {
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    if let Some(0) = args.coordinator_max_iterations {
        bail!("--coordinator-max-iterations must be at least 1");
    }
    let target_branch = args.branch.trim();
    validate_branch_name(target_branch).context("invalid BRANCH argument")?;

    let cli_prompt = if !args.prompt.is_empty() {
        let joined = args.prompt.join(" ");
        if joined.trim().is_empty() {
            bail!("PROMPT cannot be empty");
        }
        Some(joined)
    } else {
        None
    };

    let host_ctx = HostContext::from_current_env()?;
    let project_path = resolve_project_file_in_dir(&args.dir)?;
    let raw_project_yaml = fs::read_to_string(&project_path).with_context(|| {
        format!("failed to read project file '{}'", project_path.display())
    })?;
    let project = load_project_from_str(&raw_project_yaml, &project_path, &host_ctx.home)?;
    let (config, config_path) = load_or_init_config(args.config.as_deref(), &host_ctx.home)?;
    let config = apply_project_config_in_dir(config, &args.dir)?;
    let usage_tracker = TokenUsageTracker::new();

    if args.dry_run {
        return execute_swarm_run(SwarmExecutionParams {
            config: &config,
            config_path: &config_path,
            backend: args.backend,
            dry_run: true,
            max_iterations: args.max_iterations,
            coordinator_max_iterations: args.coordinator_max_iterations,
            log_file: args.log_file.as_deref(),
            project: &project,
            raw_project_yaml: &raw_project_yaml,
            target_branch,
            project_commit_message: None,
            cli_command: args.command.as_deref(),
            cli_prompt: cli_prompt.as_deref(),
            cli_name: args.name.as_deref(),
            host_ctx: &host_ctx,
            log_writer: None,
            usage_tracker: &usage_tracker,
        });
    }

    let mut log_writer = ConsoleLogger::new(args.log_file.as_deref(), should_use_color())?;
    let outcome = execute_swarm_run(SwarmExecutionParams {
        config: &config,
        config_path: &config_path,
        backend: args.backend,
        dry_run: false,
        max_iterations: args.max_iterations,
        coordinator_max_iterations: args.coordinator_max_iterations,
        log_file: args.log_file.as_deref(),
        project: &project,
        raw_project_yaml: &raw_project_yaml,
        target_branch,
        project_commit_message: None,
        cli_command: args.command.as_deref(),
        cli_prompt: cli_prompt.as_deref(),
        cli_name: args.name.as_deref(),
        host_ctx: &host_ctx,
        log_writer: Some(&mut log_writer),
        usage_tracker: &usage_tracker,
    });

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

fn run_reswarm(args: ReswarmArgs) -> Result<()> {
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    if let Some(0) = args.coordinator_max_iterations {
        bail!("--coordinator-max-iterations must be at least 1");
    }
    if let Some(cmd) = args.command.as_deref() {
        validate_agent_command(cmd)?;
    }
    let target_branch = args.branch.trim();
    validate_branch_name(target_branch).context("invalid BRANCH argument")?;

    let host_ctx = HostContext::from_current_env()?;
    let (config, config_path) = load_or_init_config(args.config.as_deref(), &host_ctx.home)?;

    let source_repo = ensure_git_repository(&args.source)?;
    let history = collect_swarm_project_history(&source_repo.repo_root, &args.from)?;

    let resolved_base: Option<(String, String)> = match args.base.as_deref() {
        Some(base_ref) => Some(resolve_git_commit(&source_repo.repo_root, base_ref)?),
        None => history
            .default_base_commit
            .clone()
            .zip(history.default_base_commit_short.clone()),
    };

    // Parse and validate every historical `.swarm/swarm.yaml` upfront before mutating git.
    let mut parsed_steps = Vec::with_capacity(history.entries.len());
    for (idx, entry) in history.entries.iter().enumerate() {
        let step_num = idx + 1;
        let virtual_path = PathBuf::from(format!(
            "{}:{}",
            entry.commit_short, SWARM_PROJECT_REL_PATH
        ));
        let parsed = load_project_from_str(&entry.yaml_content, &virtual_path, &host_ctx.home)
            .with_context(|| {
                format!(
                    "failed to parse historical '{}' at step {}/{} (commit {})",
                    SWARM_PROJECT_REL_PATH,
                    step_num,
                    history.entries.len(),
                    entry.commit_short
                )
            })?;
        let spec = parsed
            .resolve_swarm_spec(
                args.command.as_deref(),
                None,
                None,
                args.max_iterations,
                args.coordinator_max_iterations,
            )
            .with_context(|| {
                format!(
                    "invalid swarm spec in '{}' at step {}/{} (commit {})",
                    SWARM_PROJECT_REL_PATH,
                    step_num,
                    history.entries.len(),
                    entry.commit_short
                )
            })?;
        parsed_steps.push((entry, parsed, spec));
    }

    let base_desc = match &resolved_base {
        Some((_, short)) => short.clone(),
        None => "empty initial commit".to_string(),
    };
    let target_desc = match &args.dest {
        Some(dest) => format!("fresh repository at '{}'", dest.display()),
        None => format!("in-repo at '{}'", source_repo.repo_root.display()),
    };

    if args.dry_run {
        println!(
            "# Reswarm source repo: {} (from: {})",
            source_repo.repo_root.display(),
            args.from
        );
        println!(
            "# Reswarm target: {} (branch: {}, base: {})",
            target_desc, target_branch, base_desc
        );
        println!(
            "# Historical {} steps: {}",
            SWARM_PROJECT_REL_PATH,
            parsed_steps.len()
        );
        for (idx, (entry, _proj, spec)) in parsed_steps.iter().enumerate() {
            let prompt_preview = spec
                .project_goal
                .as_deref()
                .map(|g| g.lines().next().unwrap_or_default().trim())
                .unwrap_or("(per-role prompts)");
            println!(
                "#   {}. {} - {} | {} | prompt: {}",
                idx + 1,
                entry.commit_short,
                entry.subject,
                format_swarm_limits_summary(spec),
                prompt_preview
            );
        }
        return Ok(());
    }

    let base_sha = resolved_base.as_ref().map(|(sha, _)| sha.as_str());
    let target_repo = match &args.dest {
        Some(dest_dir) => {
            init_reswarm_dest_repo(&source_repo.repo_root, dest_dir, target_branch, base_sha)?
        }
        None => {
            create_reswarm_branch_in_repo(&source_repo.repo_root, target_branch, base_sha)?;
            source_repo.clone()
        }
    };

    let comms_root = match &args.commdir {
        Some(dir) => {
            fs::create_dir_all(dir).with_context(|| {
                format!("failed to create reswarm commdir '{}'", dir.display())
            })?;
            dir.clone()
        }
        None => {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "ai-reswarm-comms-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).with_context(|| {
                format!(
                    "failed to create temporary reswarm commdir '{}'",
                    dir.display()
                )
            })?;
            dir
        }
    };

    let mut log_writer = ConsoleLogger::new(args.log_file.as_deref(), should_use_color())?;
    let usage_tracker = TokenUsageTracker::new();
    let total_steps = parsed_steps.len();

    let _ = writeln!(
        log_writer,
        "[ai reswarm] Replaying {} historical {} commit(s) from '{}' ({}) onto branch '{}' ({}, base: {})",
        total_steps,
        SWARM_PROJECT_REL_PATH,
        source_repo.repo_root.display(),
        args.from,
        target_branch,
        target_desc,
        base_desc
    );
    let _ = log_writer.flush();

    let mut overall_outcome: Result<()> = Ok(());
    for (idx, (entry, mut project, _spec)) in parsed_steps.into_iter().enumerate() {
        let step_num = idx + 1;
        let step_commdir = comms_root.join(format!("step-{step_num:02}-{}", entry.commit_short));
        fs::create_dir_all(&step_commdir).with_context(|| {
            format!(
                "failed to create step commdir '{}'",
                step_commdir.display()
            )
        })?;
        project.cwd = target_repo.repo_root.clone();
        project.commdir = step_commdir;

        let _ = writeln!(
            log_writer,
            "\n[ai reswarm] === Step {step_num}/{total_steps}: replaying {} from {} ({}) ===",
            SWARM_PROJECT_REL_PATH, entry.commit_short, entry.subject
        );
        let _ = log_writer.flush();

        let commit_msg = format!(
            "reswarm({step_num}/{total_steps}): replay {SWARM_PROJECT_REL_PATH} from {}",
            entry.commit_short
        );

        let step_res = execute_swarm_run(SwarmExecutionParams {
            config: &config,
            config_path: &config_path,
            backend: args.backend,
            dry_run: false,
            max_iterations: args.max_iterations,
            coordinator_max_iterations: args.coordinator_max_iterations,
            log_file: args.log_file.as_deref(),
            project: &project,
            raw_project_yaml: &entry.yaml_content,
            target_branch,
            project_commit_message: Some(commit_msg),
            cli_command: args.command.as_deref(),
            cli_prompt: None,
            cli_name: None,
            host_ctx: &host_ctx,
            log_writer: Some(&mut log_writer),
            usage_tracker: &usage_tracker,
        })
        .with_context(|| {
            format!(
                "reswarm failed at step {step_num}/{total_steps} (commit {})",
                entry.commit_short
            )
        });

        if let Err(err) = step_res {
            overall_outcome = Err(err);
            break;
        }
    }

    let token_report = usage_tracker.build_report();
    match overall_outcome {
        Ok(()) => {
            let final_head_short = resolve_git_commit(&target_repo.repo_root, target_branch)
                .map(|(_, short)| short)
                .unwrap_or_else(|_| target_branch.to_string());
            let repo_esc = shell_escape(&target_repo.repo_root.to_string_lossy());
            let target_esc = shell_escape(target_branch);
            println!(
                "\n=== Reswarm Completed ({} {} replayed onto '{}') ===",
                total_steps,
                if total_steps == 1 { "step" } else { "steps" },
                target_branch
            );
            println!(
                "Repository: {} (branch '{}' at {})",
                target_repo.repo_root.display(),
                target_branch,
                final_head_short
            );
            println!(
                "Inspect: git -C {repo_esc} log --oneline {target_esc}"
            );
            println!("Comms logs root: {}", comms_root.display());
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
    target: &str,
    project_commit: &SwarmProjectCommitOutcome,
    branch_outcomes: &[SwarmBranchOutcome],
    log_file: Option<&Path>,
    log_writer: &mut ConsoleLogger,
    usage_tracker: &TokenUsageTracker,
) -> Result<()> {
    let kept: Vec<SwarmBranchOutcome> = branch_outcomes.iter().filter(|b| b.kept).cloned().collect();
    if kept.is_empty() {
        let action = if project_commit.branch_created {
            "created"
        } else {
            "updated"
        };
        let repo_esc = shell_escape(&repo.repo_root.to_string_lossy());
        let target_esc = shell_escape(target);
        println!(
            "\n=== Swarm Git Merge (target: {}, {}) ===",
            target, action
        );
        if project_commit.committed {
            println!(
                "Committed {} on '{}' ({}); no additional worker commits were produced.",
                SWARM_PROJECT_REL_PATH, target, project_commit.commit_short
            );
        } else {
            println!(
                "Branch '{}' is at {} (no new worker commits were produced).",
                target, project_commit.commit_short
            );
        }
        for b in branch_outcomes.iter().filter(|b| !b.kept) {
            println!("\n- '{}': no commits (temporary branch removed)", b.agent_name);
        }
        println!(
            "\nReview: git -C {repo_esc} diff {}..{target_esc}",
            project_commit.previous_head_short
        );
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
        let merge_label = format!("merge:{}", conflict.agent_name);
        let merge_prefix = format!("[ai swarm:{merge_label}]");
        let merge_err_logger = log_writer.clone();
        run_merge_agent_loop_with_log_and_tracker(
            config,
            &merge_opts,
            ctx,
            inspector,
            log_writer,
            Some(usage_tracker),
            |inv, on_line| {
                let mut err_sink =
                    merge_err_logger.writer_for_source(LogSource::Agent(merge_label.clone()));
                inv.run_capturing_output_cancellable_with_cbs(
                    None,
                    |line| on_line(line),
                    |err_line| {
                        if !err_line.trim().is_empty() {
                            let _ = writeln!(err_sink, "{merge_prefix}   [stderr] {err_line}");
                            let _ = err_sink.flush();
                        }
                    },
                )
            },
        )
    });

    match merge_result {
        Ok(mut merge_outcome) => {
            // Reflect the branch creation state and pre-swarm base from before `.swarm/swarm.yaml`
            // was committed so the reported summary and PR diff span the entire swarm run.
            merge_outcome.branch_created = project_commit.branch_created;
            merge_outcome.previous_head = project_commit.previous_head.clone();
            merge_outcome.previous_head_short = project_commit.previous_head_short.clone();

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
                project_commit,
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
    project_commit: &SwarmProjectCommitOutcome,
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
        "Target branch '{}' is now at {} (was {}), ready for a PR.",
        merge_outcome.target_branch,
        merge_outcome.final_head_short,
        merge_outcome.previous_head_short
    );
    if project_commit.committed {
        println!(
            "Recorded {} at commit {}.",
            SWARM_PROJECT_REL_PATH, project_commit.commit_short
        );
    }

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
    let project_path = resolve_project_file_in_dir(&args.dir)?;
    let project = load_project(&project_path, &ctx.home)?;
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

    let forward_ports = resolve_forward_host_ports(&config, &review_command, &base_overrides)?;
    let pi_perms =
        (review_tool == ToolName::Pi).then(|| config.effective_pi_permissions(&review_command));

    let inspector = GitReviewInspector;
    if args.dry_run {
        let port_dry_plan = plan_host_port_forwarding_dry_run(&forward_ports, &ctx)?;
        port_dry_plan.apply_to_overrides(&mut base_overrides);
        let pi_dry_plan = pi_perms.as_ref().map(|perms| {
            let plan = plan_pi_settings_dry_run(perms, &ctx);
            plan.apply_to_overrides(&mut base_overrides);
            plan
        });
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
        if let Some(summary) = port_dry_plan.summary_line() {
            println!("# Forwarded host ports: {summary}");
        }
        if let Some(ref pi_plan) = pi_dry_plan {
            println!("# Pi permissions: {}", pi_plan.summary);
        }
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

    let staged_ports = prepare_host_port_forwarding(&forward_ports, &ctx)?;
    if let Some(ref ports) = staged_ports {
        ports.apply_to_overrides(&mut base_overrides);
    }

    let staged_pi_settings = match pi_perms {
        Some(ref perms) => Some(prepare_pi_settings(perms, &ctx)?),
        None => None,
    };
    if let Some(ref pi_settings) = staged_pi_settings {
        pi_settings.apply_to_overrides(&mut base_overrides);
    }

    let staged_mcp =
        prepare_mcp_forwarding_with_pi_host(&resolved_mcp, host_pi_mcp.as_ref(), &ctx)?;
    if let Some(ref mcp) = staged_mcp {
        mcp.apply_to_overrides(&mut base_overrides);
    }

    let mut log_writer = ConsoleLogger::new(args.log_file.as_deref(), should_use_color())?;
    if let Some(summary) = staged_ports.as_ref().and_then(|p| p.summary_line()) {
        let _ = writeln!(log_writer, "[ai review]   forwarded host ports: {summary}");
    }
    if let Some(ref pi_settings) = staged_pi_settings {
        let _ = writeln!(
            log_writer,
            "[ai review]   pi permissions: {}",
            pi_settings.summary()
        );
    }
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
        Box::new(log_writer.writer_for_source(LogSource::Comms)),
    )?;
    let opts = ReviewOptions {
        command: review_command,
        name: name.clone(),
        comms_socket_dir: comms_guard.socket_dir().to_path_buf(),
        focus,
        base_ref: args.base,
        max_iterations: args.max_iterations,
        overrides: base_overrides,
    };

    let mut review_agent_log = log_writer.writer_for_source(LogSource::Agent(name.clone()));
    let review_err_logger = log_writer.clone();
    let result = run_review_loop_with_log(
        &config,
        &opts,
        &ctx,
        &inspector,
        &mut review_agent_log,
        |inv, on_line| {
            let mut err_sink =
                review_err_logger.writer_for_source(LogSource::Agent(name.clone()));
            inv.run_capturing_output_with_cbs(
                |line| on_line(line),
                |err_line| {
                    if !err_line.trim().is_empty() {
                        let _ = writeln!(err_sink, "[ai review]   [stderr] {err_line}");
                        let _ = err_sink.flush();
                    }
                },
            )
        },
    )?;
    drop(comms_guard);
    drop(staged_mcp);
    drop(staged_pi_settings);
    drop(staged_ports);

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

fn run_config(args: ConfigArgs) -> Result<()> {
    match args.command {
        ConfigCommands::Show(show_args) => {
            print!("{}", show_args.target.default_stanza());
            Ok(())
        }
        ConfigCommands::File => {
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .context("HOME environment variable is not set")?;
            println!("{}", default_config_path(&home).display());
            Ok(())
        }
        ConfigCommands::Format => {
            print!("{}", format_config_guidance());
            Ok(())
        }
        ConfigCommands::Mount(mount_args) => {
            print!(
                "{}",
                format_mount_instructions(&mount_args.host_dir, &mount_args.container_dir)
            );
            Ok(())
        }
        ConfigCommands::Port(port_args) => {
            print!("{}", format_port_forward_stanza(port_args.port)?);
            Ok(())
        }
    }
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
        Commands::Reswarm(args) => run_reswarm(args),
        Commands::Review(args) => run_review(args),
        Commands::Config(args) => run_config(args),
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

        let cli = Cli::try_parse_from(["ai", "project", "new", "."]).unwrap();
        let Commands::Project(ProjectArgs {
            command: ProjectCommands::New(new_args),
        }) = cli.command
        else {
            panic!("expected project new subcommand");
        };
        assert_eq!(new_args.dir, PathBuf::from("."));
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
            "/tmp/my-project",
        ])
        .unwrap();
        let Commands::Project(ProjectArgs {
            command: ProjectCommands::New(new_args),
        }) = cli.command
        else {
            panic!("expected project new subcommand");
        };
        assert_eq!(new_args.dir, PathBuf::from("/tmp/my-project"));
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
    fn parses_swarm_dir_branch_optional_command_and_optional_prompt() {
        let cli = Cli::try_parse_from(["ai", "swarm", ".", "feature/my-pr"]).unwrap();
        let Commands::Swarm(swarm) = cli.command else {
            panic!("expected swarm subcommand");
        };
        assert_eq!(swarm.dir, PathBuf::from("."));
        assert_eq!(swarm.branch, "feature/my-pr");
        assert!(swarm.command.is_none());
        assert!(swarm.prompt.is_empty());
        assert!(swarm.name.is_none());
        assert!(swarm.token_report.is_none());
        assert_eq!(swarm.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert!(swarm.coordinator_max_iterations.is_none());
        assert!(!swarm.dry_run);
        assert!(!swarm.no_prompt);

        let cli = Cli::try_parse_from(["ai", "swarm", ".", "feature/my-pr", "agy"]).unwrap();
        let Commands::Swarm(swarm) = cli.command else {
            panic!("expected swarm subcommand");
        };
        assert_eq!(swarm.dir, PathBuf::from("."));
        assert_eq!(swarm.branch, "feature/my-pr");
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
            "/tmp/my-proj",
            "feature/swarm-out",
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
        assert_eq!(swarm.dir, PathBuf::from("/tmp/my-proj"));
        assert_eq!(swarm.branch, "feature/swarm-out");
        assert_eq!(swarm.command.as_deref(), Some("agy"));
        assert_eq!(swarm.prompt, vec!["fix", "the", "bug"]);

        // `--ubuntu` is no longer a swarm option (it moved to `build` / `rebuild`).
        assert!(Cli::try_parse_from([
            "ai",
            "swarm",
            "--ubuntu",
            "24.04",
            ".",
            "feat",
            "agy"
        ])
        .is_err());
    }

    #[test]
    fn swarm_requires_dir_and_branch() {
        assert!(Cli::try_parse_from(["ai", "swarm"]).is_err());
        assert!(Cli::try_parse_from(["ai", "swarm", "."]).is_err());
    }

    #[test]
    fn parses_reswarm_subcommand() {
        assert!(Cli::try_parse_from(["ai", "reswarm"]).is_err());

        let cli = Cli::try_parse_from(["ai", "reswarm", "recreated-v2"]).unwrap();
        let Commands::Reswarm(rs) = cli.command else {
            panic!("expected reswarm subcommand");
        };
        assert_eq!(rs.branch, "recreated-v2");
        assert_eq!(rs.source, PathBuf::from("."));
        assert_eq!(rs.from, "HEAD");
        assert!(rs.base.is_none());
        assert!(rs.dest.is_none());
        assert!(rs.commdir.is_none());
        assert!(rs.command.is_none());
        assert!(!rs.dry_run);

        let cli = Cli::try_parse_from([
            "ai",
            "reswarm",
            "--dry-run",
            "--backend",
            "bwrap",
            "--source",
            "/tmp/src-repo",
            "--from",
            "main",
            "--base",
            "abc1234",
            "--dest",
            "/tmp/fresh-repo",
            "--commdir",
            "/tmp/reswarm-comms",
            "--command",
            "pi",
            "--max-iterations",
            "6",
            "--coordinator-max-iterations",
            "10",
            "--log-file",
            "/tmp/reswarm.log",
            "--token-report",
            "/tmp/reswarm-tokens.json",
            "recreate/main",
        ])
        .unwrap();
        let Commands::Reswarm(rs) = cli.command else {
            panic!("expected reswarm subcommand");
        };
        assert!(rs.dry_run);
        assert_eq!(rs.backend, Some(BackendKind::Bwrap));
        assert_eq!(rs.source, PathBuf::from("/tmp/src-repo"));
        assert_eq!(rs.from, "main");
        assert_eq!(rs.base.as_deref(), Some("abc1234"));
        assert_eq!(rs.dest, Some(PathBuf::from("/tmp/fresh-repo")));
        assert_eq!(rs.commdir, Some(PathBuf::from("/tmp/reswarm-comms")));
        assert_eq!(rs.command.as_deref(), Some("pi"));
        assert_eq!(rs.max_iterations, 6);
        assert_eq!(rs.coordinator_max_iterations, Some(10));
        assert_eq!(rs.log_file, Some(PathBuf::from("/tmp/reswarm.log")));
        assert_eq!(
            rs.token_report,
            Some(PathBuf::from("/tmp/reswarm-tokens.json"))
        );
        assert_eq!(rs.branch, "recreate/main");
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
        let err_reswarm_h = Cli::try_parse_from(["ai", "reswarm", "--help"]).unwrap_err();
        assert_eq!(err_reswarm_h.kind(), ErrorKind::DisplayHelp);
        let err_review_h = Cli::try_parse_from(["ai", "review", "--help"]).unwrap_err();
        assert_eq!(err_review_h.kind(), ErrorKind::DisplayHelp);
        let err_cfg_h = Cli::try_parse_from(["ai", "config", "--help"]).unwrap_err();
        assert_eq!(err_cfg_h.kind(), ErrorKind::DisplayHelp);
        let err_cfg_show_h = Cli::try_parse_from(["ai", "config", "show", "--help"]).unwrap_err();
        assert_eq!(err_cfg_show_h.kind(), ErrorKind::DisplayHelp);
        let err_cfg_file_h = Cli::try_parse_from(["ai", "config", "file", "--help"]).unwrap_err();
        assert_eq!(err_cfg_file_h.kind(), ErrorKind::DisplayHelp);
    }

    #[test]
    fn parses_config_show_and_file_subcommands() {
        assert!(Cli::try_parse_from(["ai", "config"]).is_err());
        assert!(Cli::try_parse_from(["ai", "config", "show"]).is_err());
        assert!(Cli::try_parse_from(["ai", "config", "show", "bash"]).is_err());
        assert!(Cli::try_parse_from(["ai", "config", "show", "unknown"]).is_err());
        assert!(Cli::try_parse_from(["ai", "config", "file", "extra"]).is_err());

        for (arg, expected) in [
            ("shell", ConfigTarget::Shell),
            ("agy", ConfigTarget::Agy),
            ("pi", ConfigTarget::Pi),
        ] {
            let cli = Cli::try_parse_from(["ai", "config", "show", arg]).unwrap();
            let Commands::Config(ConfigArgs {
                command: ConfigCommands::Show(show),
            }) = cli.command
            else {
                panic!("expected config show subcommand for {arg}");
            };
            assert_eq!(show.target, expected);
        }

        let cli = Cli::try_parse_from(["ai", "config", "file"]).unwrap();
        let Commands::Config(ConfigArgs {
            command: ConfigCommands::File,
        }) = cli.command
        else {
            panic!("expected config file subcommand");
        };

        let cli = Cli::try_parse_from(["ai", "config", "format"]).unwrap();
        let Commands::Config(ConfigArgs {
            command: ConfigCommands::Format,
        }) = cli.command
        else {
            panic!("expected config format subcommand");
        };

        let cli = Cli::try_parse_from(["ai", "config", "mount", "/host/data", "/mnt/data"]).unwrap();
        let Commands::Config(ConfigArgs {
            command: ConfigCommands::Mount(mount),
        }) = cli.command
        else {
            panic!("expected config mount subcommand");
        };
        assert_eq!(mount.host_dir, "/host/data");
        assert_eq!(mount.container_dir, "/mnt/data");
        assert!(Cli::try_parse_from(["ai", "config", "mount", "/host/data"]).is_err());

        let cli = Cli::try_parse_from(["ai", "config", "port", "8080"]).unwrap();
        let Commands::Config(ConfigArgs {
            command: ConfigCommands::Port(port),
        }) = cli.command
        else {
            panic!("expected config port subcommand");
        };
        assert_eq!(port.port, 8080);
        assert!(Cli::try_parse_from(["ai", "config", "port"]).is_err());
        assert!(Cli::try_parse_from(["ai", "config", "port", "notaport"]).is_err());
    }

    #[test]
    fn parses_review_subcommand_with_and_without_focus() {
        let cli = Cli::try_parse_from(["ai", "review", "."]).unwrap();
        let Commands::Review(rev) = cli.command else {
            panic!("expected review subcommand");
        };
        assert_eq!(rev.dir, PathBuf::from("."));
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
            "/tmp/my-proj",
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
        assert_eq!(rev.dir, PathBuf::from("/tmp/my-proj"));
        assert_eq!(rev.focus, vec!["check", "error", "handling"]);

        assert!(Cli::try_parse_from(["ai", "review"]).is_err());
    }
}
