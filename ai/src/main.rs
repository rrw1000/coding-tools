use ai::agent::git::{
    stage_and_commit, write_commit_message, GitReviewInspector, GitWorktreeInspector,
    WorktreeInspector,
};
use ai::agent::{
    build_first_invocation, run_agent_composition_with_log, run_agent_loop_with_log,
    validate_agent_name, AgentOptions, DEFAULT_MAX_ITERATIONS,
};
use ai::comms::{allocate_socket_dir_path, build_comms_server_plan, start_comms_server_with_log};
use ai::isolate::config::{
    default_config_path, ensure_default_config, load_config, BackendKind, Config, WorkdirAccess,
};
use ai::isolate::credentials::stage_agy_host_credentials;
use ai::isolate::image::{
    ensure_docker_image_ready_for, ensure_docker_image_ready_with_config, run_image_build,
};
use ai::isolate::runner::{
    build_invocation, resolve_commdir, resolve_docker_target, shell_escape, HostContext,
    InvocationOverrides,
};
use ai::project::{create_project_file, load_project, NewProjectOptions};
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

    /// Manage project YAML files (cwd, commdir, agent name, and prompt)
    Project(ProjectArgs),

    /// Run an AI coding agent autonomously inside an isolated container until a prompt is complete
    Agent(AgentArgs),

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

    /// Maximum number of autonomous iterations before stopping
    #[arg(long, default_value_t = DEFAULT_MAX_ITERATIONS, value_name = "N")]
    pub max_iterations: usize,

    /// Skip the interactive commit approval prompt and leave changes in the working tree
    #[arg(long)]
    pub no_prompt: bool,

    /// Also write the per-iteration agent activity log to a file
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Override the agent name (single-agent mode when no multi-agent 'agents' stanza is set)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Path to project YAML file defining cwd, commdir, prompt, and optional agents composition
    #[arg(value_name = "PROJECT")]
    pub project: PathBuf,

    /// Optional agent command override (defaults to per-agent command in project YAML, or 'agy')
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
    let staged_creds = if cmd_name == "agy" && !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };
    let overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        workdir_access: None,
        comms_socket_dir: None,
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
    };
    let invocation = build_invocation(&config, cmd_name, user_args, &overrides, &ctx)?;

    if args.dry_run {
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    if let Some(target) = resolve_docker_target(&config, cmd_name, &overrides)? {
        ensure_docker_image_ready_with_config(
            &target.image,
            target.block_local_network,
            Some(&config_path),
        )?;
    }

    if staged_creds
        .as_ref()
        .is_some_and(|c| c.has_temp_files())
    {
        let code = invocation.run_interactive()?;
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
    let is_interactive = ctx.is_tty;
    let project = load_project(&args.project, &ctx.home)?;
    let instances = project.expand_agent_instances(
        args.command.as_deref(),
        cli_prompt.as_deref(),
        args.name.as_deref(),
        args.max_iterations,
    )?;
    let (commdir, _) = resolve_commdir(&project.commdir)?;

    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;
    let ctx = ctx.with_workdir(&project.cwd)?;
    let needs_agy_creds = !args.dry_run && instances.iter().any(|inst| inst.command == "agy");
    let staged_creds = if needs_agy_creds {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let base_overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        workdir_access: None,
        comms_socket_dir: None,
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
    };

    let inspector = GitWorktreeInspector;
    let all_names: Vec<String> = instances.iter().map(|i| i.name.clone()).collect();

    if args.dry_run {
        let placeholder_sock_dir = allocate_socket_dir_path(&ctx);
        let comms_plan = build_comms_server_plan(
            &config,
            args.backend,
            None,
            &commdir,
            &placeholder_sock_dir,
            &ctx,
        )?;
        println!("# Comms server (logs to {})", commdir.display());
        println!("{}", comms_plan.invocation.format_shell_command());

        for inst in &instances {
            let teammates: Vec<String> = all_names
                .iter()
                .filter(|n| **n != inst.name)
                .cloned()
                .collect();
            let mut overrides = base_overrides.clone();
            if inst.readonly {
                overrides.workdir_access = Some(WorkdirAccess::ReadOnly);
            }
            let opts = AgentOptions {
                command: inst.command.clone(),
                name: inst.name.clone(),
                comms_socket_dir: placeholder_sock_dir.clone(),
                teammates,
                prompt: inst.prompt.clone(),
                max_iterations: inst.max_iterations,
                overrides,
            };
            let invocation = build_first_invocation(&config, &opts, &ctx, &inspector)?;
            let access_tag = if inst.readonly { " [read-only]" } else { "" };
            println!("\n# Agent '{}'{}", inst.name, access_tag);
            println!("{}", invocation.format_shell_command());
        }
        return Ok(());
    }

    let mut checked_images: BTreeSet<String> = BTreeSet::new();
    let mut checked_targets: BTreeSet<(String, bool)> = BTreeSet::new();
    for inst in &instances {
        if let Some(target) = resolve_docker_target(&config, &inst.command, &base_overrides)? {
            if checked_targets.insert((target.image.clone(), target.block_local_network)) {
                ensure_docker_image_ready_for(
                    &target.image,
                    target.block_local_network,
                    true,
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

    if instances.len() == 1 {
        let inst = &instances[0];
        let mut overrides = base_overrides;
        if inst.readonly {
            overrides.workdir_access = Some(WorkdirAccess::ReadOnly);
        }
        let opts = AgentOptions {
            command: inst.command.clone(),
            name: inst.name.clone(),
            comms_socket_dir,
            teammates: Vec::new(),
            prompt: inst.prompt.clone(),
            max_iterations: inst.max_iterations,
            overrides,
        };
        let result = run_agent_loop_with_log(
            &config,
            &opts,
            &ctx,
            &inspector,
            &mut log_writer,
            |inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
        )?;
        drop(comms_guard);

        let iter_label = if result.iterations_run == 1 {
            "iteration"
        } else {
            "iterations"
        };
        println!(
            "\n=== Agent Completed ({} {}) ===",
            result.iterations_run, iter_label
        );

        if !result.summary.is_empty() {
            println!("\nSummary:\n{}", result.summary);
        }

        return finalize_agent_changes(
            &ctx.cwd,
            &commdir,
            &result.final_worktree,
            result.head_moved,
            &result.commit_message,
            args.log_file.as_deref(),
            is_interactive,
            args.no_prompt,
        );
    }

    let _ = writeln!(
        log_writer,
        "[ai agent] Starting agent composition ({} instances: {})",
        instances.len(),
        all_names.join(", ")
    );
    let _ = writeln!(
        log_writer,
        "[ai agent]   comms log directory: {}",
        commdir.display()
    );
    let _ = log_writer.flush();

    let outcomes = run_agent_composition_with_log(
        &config,
        &instances,
        &comms_socket_dir,
        &base_overrides,
        &ctx,
        &inspector,
        &mut log_writer,
        |_agent_name, inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
    );
    drop(comms_guard);

    let mut failures = Vec::new();
    let mut head_moved = false;
    let mut primary_commit_message: Option<String> = None;
    let mut fallback_commit_message: Option<String> = None;

    println!(
        "\n=== Agent Composition Summary ({} instances) ===",
        outcomes.len()
    );
    for outcome in &outcomes {
        match &outcome.result {
            Ok(res) => {
                let iter_label = if res.iterations_run == 1 {
                    "iteration"
                } else {
                    "iterations"
                };
                let access_tag = if outcome.instance.readonly {
                    " [read-only]"
                } else {
                    ""
                };
                println!(
                    "\n- '{}'{} completed in {} {}",
                    outcome.instance.name, access_tag, res.iterations_run, iter_label
                );
                if !res.summary.is_empty() {
                    println!("  Summary:\n{}", indent_block(&res.summary, "    "));
                }
                if res.head_moved {
                    head_moved = true;
                }
                if !res.commit_message.trim().is_empty() {
                    if !outcome.instance.readonly && primary_commit_message.is_none() {
                        primary_commit_message = Some(res.commit_message.clone());
                    } else if fallback_commit_message.is_none() {
                        fallback_commit_message = Some(res.commit_message.clone());
                    }
                }
            }
            Err(err) => {
                println!("\n- '{}' FAILED: {err}", outcome.instance.name);
                failures.push(format!("{}: {err}", outcome.instance.name));
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "{} of {} agents failed ({}). Any partial changes remain in the working tree; comms logs are in '{}'.",
            failures.len(),
            outcomes.len(),
            failures.join("; "),
            commdir.display()
        );
    }

    let final_worktree = inspector.snapshot(&ctx.cwd);
    let commit_message = primary_commit_message
        .or(fallback_commit_message)
        .unwrap_or_else(|| "Apply changes from agent composition".to_string());

    finalize_agent_changes(
        &ctx.cwd,
        &commdir,
        &final_worktree,
        head_moved,
        &commit_message,
        args.log_file.as_deref(),
        is_interactive,
        args.no_prompt,
    )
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
    commdir: &Path,
    final_worktree: &ai::agent::git::WorktreeSnapshot,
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

    println!("Comms log directory: {}", commdir.display());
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
    let staged_creds = if !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let base_overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: None,
        workdir_access: Some(WorkdirAccess::ReadOnly),
        comms_socket_dir: None,
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
        extra_env: BTreeMap::new(),
    };

    let inspector = GitReviewInspector;
    if args.dry_run {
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
            command: DEFAULT_REVIEW_AGENT.to_string(),
            name: name.clone(),
            comms_socket_dir: placeholder_sock_dir,
            focus,
            base_ref: args.base,
            max_iterations: args.max_iterations,
            overrides: base_overrides,
        };
        let invocation = build_first_review_invocation(&config, &opts, &ctx, &inspector)?;
        println!("# Comms server (logs to {})", commdir.display());
        println!("{}", comms_plan.invocation.format_shell_command());
        println!("\n# Review agent '{}'", name);
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    let mut checked_images: BTreeSet<String> = BTreeSet::new();
    if let Some(target) = resolve_docker_target(&config, DEFAULT_REVIEW_AGENT, &base_overrides)? {
        ensure_docker_image_ready_for(
            &target.image,
            target.block_local_network,
            true,
            Some(&config_path),
        )?;
        checked_images.insert(target.image);
    }
    let comms_backend = args.backend.unwrap_or(config.backend);
    if comms_backend == BackendKind::Docker && !checked_images.contains(&config.docker.image) {
        ensure_docker_image_ready_for(&config.docker.image, false, true, Some(&config_path))?;
    }

    let mut log_writer = SharedDualWriter::new(args.log_file.as_deref())?;
    let comms_guard = start_comms_server_with_log(
        &config,
        args.backend,
        None,
        &commdir,
        &ctx,
        Box::new(log_writer.clone()),
    )?;
    let opts = ReviewOptions {
        command: DEFAULT_REVIEW_AGENT.to_string(),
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
        Commands::Project(args) => run_project(args),
        Commands::Agent(args) => run_agent(args),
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
        assert_eq!(new_args.prompt.as_deref(), Some("build feature X"));
        assert!(new_args.force);
    }

    #[test]
    fn parses_agent_project_optional_command_and_optional_prompt() {
        let cli = Cli::try_parse_from(["ai", "agent", "project.yaml"]).unwrap();
        let Commands::Agent(agent) = cli.command else {
            panic!("expected agent subcommand");
        };
        assert_eq!(agent.project, PathBuf::from("project.yaml"));
        assert!(agent.command.is_none());
        assert!(agent.prompt.is_empty());
        assert!(agent.name.is_none());
        assert_eq!(agent.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert!(!agent.dry_run);
        assert!(!agent.no_prompt);

        let cli = Cli::try_parse_from(["ai", "agent", "project.yaml", "agy"]).unwrap();
        let Commands::Agent(agent) = cli.command else {
            panic!("expected agent subcommand");
        };
        assert_eq!(agent.project, PathBuf::from("project.yaml"));
        assert_eq!(agent.command.as_deref(), Some("agy"));
        assert!(agent.prompt.is_empty());

        let cli = Cli::try_parse_from([
            "ai",
            "agent",
            "--dry-run",
            "--backend",
            "bwrap",
            "--max-iterations",
            "4",
            "--no-prompt",
            "--log-file",
            "/tmp/agent.log",
            "--name",
            "worker_a",
            "my-proj.yaml",
            "agy",
            "fix",
            "the",
            "bug",
        ])
        .unwrap();
        let Commands::Agent(agent) = cli.command else {
            panic!("expected agent subcommand");
        };
        assert!(agent.dry_run);
        assert!(agent.no_prompt);
        assert_eq!(agent.log_file, Some(PathBuf::from("/tmp/agent.log")));
        assert_eq!(agent.backend, Some(BackendKind::Bwrap));
        assert_eq!(agent.max_iterations, 4);
        assert_eq!(agent.name.as_deref(), Some("worker_a"));
        assert_eq!(agent.project, PathBuf::from("my-proj.yaml"));
        assert_eq!(agent.command.as_deref(), Some("agy"));
        assert_eq!(agent.prompt, vec!["fix", "the", "bug"]);

        // `--ubuntu` is no longer an agent option (it moved to `build` / `rebuild`).
        assert!(
            Cli::try_parse_from(["ai", "agent", "--ubuntu", "24.04", "project.yaml", "agy"])
                .is_err()
        );
    }

    #[test]
    fn agent_requires_project() {
        assert!(Cli::try_parse_from(["ai", "agent"]).is_err());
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
        assert_eq!(rev.project, PathBuf::from("my-proj.yaml"));
        assert_eq!(rev.focus, vec!["check", "error", "handling"]);

        assert!(Cli::try_parse_from(["ai", "review"]).is_err());
    }
}
