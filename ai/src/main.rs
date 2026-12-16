use ai::agent::git::{
    stage_and_commit, write_commit_message, GitReviewInspector, GitWorktreeInspector,
};
use ai::agent::{
    build_first_invocation, run_agent_loop_with_log, validate_agent_command, validate_agent_name,
    AgentOptions, DEFAULT_MAX_ITERATIONS,
};
use ai::isolate::config::{
    default_config_path, ensure_default_config, load_config, BackendKind, Config, WorkdirAccess,
};
use ai::isolate::credentials::stage_agy_host_credentials;
use ai::isolate::image::{ensure_docker_image_ready_with_config, run_image_build};
use ai::isolate::runner::{
    build_invocation, resolve_commdir, resolve_docker_target, shell_escape, HostContext,
    InvocationOverrides,
};
use ai::review::{
    build_first_review_invocation, format_review_report, run_review_loop_with_log, ReviewOptions,
    DEFAULT_REVIEW_AGENT, DEFAULT_REVIEW_MAX_ITERATIONS,
};
use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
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

    /// Run an AI coding agent autonomously inside an isolated container until a prompt is complete
    Agent(AgentArgs),

    /// Run an AI code review for style, logic, and security issues inside a read-only isolated container
    Review(ReviewArgs),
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

    /// Directory to expose inside the container
    #[arg(value_name = "CWD")]
    pub cwd: PathBuf,

    /// Shared host directory mapped to /comms inside the container for inter-agent communication
    #[arg(value_name = "COMMDIR")]
    pub commdir: PathBuf,

    /// Name identifying this agent (used in /comms filenames: <date>_<time>_<name>.txt)
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Agent command to run (currently only 'agy' is supported)
    #[arg(value_name = "COMMAND")]
    pub command: String,

    /// Task prompt for the agent
    #[arg(value_name = "PROMPT", required = true, num_args = 1..)]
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

    /// Directory to inspect inside the container (mounted read-only)
    #[arg(value_name = "CWD")]
    pub cwd: PathBuf,

    /// Shared host directory mapped to /comms inside the container for inter-agent communication
    #[arg(value_name = "COMMDIR")]
    pub commdir: PathBuf,

    /// Name identifying this agent (used in /comms filenames: <date>_<time>_<name>.txt)
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Optional extra review instructions or focus areas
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
        comms_dir: None,
        extra_copies: staged_creds
            .as_ref()
            .map(|c| c.seed_copies())
            .unwrap_or_default(),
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

fn run_agent(args: AgentArgs) -> Result<()> {
    validate_agent_command(&args.command)?;
    validate_agent_name(&args.name)?;
    let (commdir, _) = resolve_commdir(&args.commdir)?;
    let prompt = args.prompt.join(" ");
    if prompt.trim().is_empty() {
        bail!("PROMPT cannot be empty");
    }
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }

    let ctx = HostContext::from_current_env()?;
    let is_interactive = ctx.is_tty;
    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;
    let ctx = ctx.with_workdir(&args.cwd)?;
    let staged_creds = if args.command == "agy" && !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let opts = AgentOptions {
        command: args.command,
        name: args.name,
        commdir: commdir.clone(),
        prompt,
        max_iterations: args.max_iterations,
        overrides: InvocationOverrides {
            backend: args.backend,
            docker_image: None,
            workdir_access: None,
            comms_dir: Some(commdir),
            extra_copies: staged_creds
                .as_ref()
                .map(|c| c.seed_copies())
                .unwrap_or_default(),
        },
    };

    let inspector = GitWorktreeInspector;
    if args.dry_run {
        let invocation = build_first_invocation(&config, &opts, &ctx, &inspector)?;
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    if let Some(target) = resolve_docker_target(&config, &opts.command, &opts.overrides)? {
        ensure_docker_image_ready_with_config(
            &target.image,
            target.block_local_network,
            Some(&config_path),
        )?;
    }

    let mut log_writer = DualWriter::new(args.log_file.as_deref())?;
    let result = run_agent_loop_with_log(
        &config,
        &opts,
        &ctx,
        &inspector,
        &mut log_writer,
        |inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
    )?;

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

    if result.head_moved {
        eprintln!(
            "\nWarning: git HEAD changed during the agent run; review 'git log' carefully before committing."
        );
    }

    if result.final_worktree.is_git_repo {
        println!("\nWorking tree changes:");
        if result.final_worktree.has_changes() {
            println!("{}", result.final_worktree.status_short);
            if !result.final_worktree.diff_stat.is_empty() {
                println!("\n{}", result.final_worktree.diff_stat);
            }
        } else {
            println!("(no uncommitted changes detected in '{}')", ctx.cwd.display());
        }
    }

    println!("\nPrepared git commit message:");
    println!("----------------------------------------");
    println!("{}", result.commit_message);
    println!("----------------------------------------");

    let saved_msg_path = match &result.final_worktree.git_dir {
        Some(git_dir) => {
            let path = write_commit_message(git_dir, &result.commit_message)?;
            println!("Saved commit message to: {}", path.display());
            Some(path)
        }
        None => None,
    };

    if let Some(log_path) = &args.log_file {
        println!("Saved activity log to: {}", log_path.display());
    }

    if result.final_worktree.is_git_repo && result.final_worktree.has_changes() {
        if let Some(msg_path) = &saved_msg_path {
            if is_interactive && !args.no_prompt && prompt_for_commit_approval()? {
                let commit_out = stage_and_commit(&ctx.cwd, msg_path)?;
                if commit_out.is_empty() {
                    println!("Committed changes.");
                } else {
                    println!("{commit_out}");
                }
                return Ok(());
            }

            let cwd_esc = shell_escape(&ctx.cwd.to_string_lossy());
            let msg_esc = shell_escape(&msg_path.to_string_lossy());
            println!("\nChanges left in the working tree for your approval.");
            println!("To commit them with the prepared message:");
            println!("  git -C {cwd_esc} add -A -- . && git -C {cwd_esc} commit -F {msg_esc}");
        }
    } else if !result.final_worktree.is_git_repo {
        println!(
            "\nNote: '{}' is not inside a git repository (or 'git' is not installed); changes remain in the working tree.",
            ctx.cwd.display()
        );
    }

    Ok(())
}

fn run_review(args: ReviewArgs) -> Result<()> {
    validate_agent_name(&args.name)?;
    let (commdir, _) = resolve_commdir(&args.commdir)?;
    if args.max_iterations == 0 {
        bail!("--max-iterations must be at least 1");
    }
    if let Some(base) = &args.base {
        if base.trim().is_empty() {
            bail!("--base ref cannot be empty");
        }
    }

    let focus_joined = args.focus.join(" ");
    let focus = if focus_joined.trim().is_empty() {
        None
    } else {
        Some(focus_joined)
    };

    let ctx = HostContext::from_current_env()?;
    let (config, config_path) = load_or_init_config(args.config.as_deref(), &ctx.home)?;
    let ctx = ctx.with_workdir(&args.cwd)?;
    let staged_creds = if !args.dry_run {
        Some(stage_agy_host_credentials(&ctx)?)
    } else {
        None
    };

    let opts = ReviewOptions {
        command: DEFAULT_REVIEW_AGENT.to_string(),
        name: args.name,
        commdir: commdir.clone(),
        focus,
        base_ref: args.base,
        max_iterations: args.max_iterations,
        overrides: InvocationOverrides {
            backend: args.backend,
            docker_image: None,
            workdir_access: Some(WorkdirAccess::ReadOnly),
            comms_dir: Some(commdir),
            extra_copies: staged_creds
                .as_ref()
                .map(|c| c.seed_copies())
                .unwrap_or_default(),
        },
    };

    let inspector = GitReviewInspector;
    if args.dry_run {
        let invocation = build_first_review_invocation(&config, &opts, &ctx, &inspector)?;
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    if let Some(target) = resolve_docker_target(&config, &opts.command, &opts.overrides)? {
        ensure_docker_image_ready_with_config(
            &target.image,
            target.block_local_network,
            Some(&config_path),
        )?;
    }

    let mut log_writer = DualWriter::new(args.log_file.as_deref())?;
    let result = run_review_loop_with_log(
        &config,
        &opts,
        &ctx,
        &inspector,
        &mut log_writer,
        |inv, on_line| inv.run_capturing_stdout_with_line_cb(|line| on_line(line)),
    )?;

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
    fn parses_agent_cwd_command_and_prompt() {
        let cli = Cli::try_parse_from([
            "ai",
            "agent",
            "/tmp/proj",
            "/tmp/comms",
            "coder-1",
            "agy",
            "add unit tests for config parsing",
        ])
        .unwrap();
        let Commands::Agent(agent) = cli.command else {
            panic!("expected agent subcommand");
        };
        assert_eq!(agent.cwd, PathBuf::from("/tmp/proj"));
        assert_eq!(agent.commdir, PathBuf::from("/tmp/comms"));
        assert_eq!(agent.name, "coder-1");
        assert_eq!(agent.command, "agy");
        assert_eq!(agent.prompt, vec!["add unit tests for config parsing"]);
        assert_eq!(agent.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert!(!agent.dry_run);
        assert!(!agent.no_prompt);
    }

    #[test]
    fn parses_agent_options_and_multi_word_prompt() {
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
            ".",
            "./comms",
            "worker_a",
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
        assert_eq!(agent.cwd, PathBuf::from("."));
        assert_eq!(agent.commdir, PathBuf::from("./comms"));
        assert_eq!(agent.name, "worker_a");
        assert_eq!(agent.command, "agy");
        assert_eq!(agent.prompt, vec!["fix", "the", "bug"]);

        // `--ubuntu` is no longer an agent option (it moved to `build` / `rebuild`).
        assert!(Cli::try_parse_from([
            "ai", "agent", "--ubuntu", "24.04", ".", "./comms", "worker_a", "agy", "hi"
        ])
        .is_err());
    }

    #[test]
    fn agent_requires_cwd_command_and_prompt() {
        assert!(Cli::try_parse_from(["ai", "agent"]).is_err());
        assert!(Cli::try_parse_from(["ai", "agent", "."]).is_err());
        assert!(Cli::try_parse_from(["ai", "agent", ".", "./comms"]).is_err());
        assert!(Cli::try_parse_from(["ai", "agent", ".", "./comms", "coder"]).is_err());
        assert!(Cli::try_parse_from(["ai", "agent", ".", "./comms", "coder", "agy"]).is_err());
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
        let err_agent_h = Cli::try_parse_from(["ai", "agent", "--help"]).unwrap_err();
        assert_eq!(err_agent_h.kind(), ErrorKind::DisplayHelp);
        let err_review_h = Cli::try_parse_from(["ai", "review", "--help"]).unwrap_err();
        assert_eq!(err_review_h.kind(), ErrorKind::DisplayHelp);
    }

    #[test]
    fn parses_review_subcommand_with_and_without_focus() {
        let cli = Cli::try_parse_from(["ai", "review", "/tmp/proj", "/tmp/comms", "reviewer-1"])
            .unwrap();
        let Commands::Review(rev) = cli.command else {
            panic!("expected review subcommand");
        };
        assert_eq!(rev.cwd, PathBuf::from("/tmp/proj"));
        assert_eq!(rev.commdir, PathBuf::from("/tmp/comms"));
        assert_eq!(rev.name, "reviewer-1");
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
            ".",
            "./comms",
            "sec_reviewer",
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
        assert_eq!(rev.cwd, PathBuf::from("."));
        assert_eq!(rev.commdir, PathBuf::from("./comms"));
        assert_eq!(rev.name, "sec_reviewer");
        assert_eq!(rev.focus, vec!["check", "error", "handling"]);

        assert!(Cli::try_parse_from(["ai", "review"]).is_err());
        assert!(Cli::try_parse_from(["ai", "review", "."]).is_err());
        assert!(Cli::try_parse_from(["ai", "review", ".", "./comms"]).is_err());
    }
}
