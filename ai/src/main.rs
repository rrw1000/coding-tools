use ai::isolate::config::{
    default_config_path, ensure_default_config, load_config, ubuntu_image, BackendKind,
};
use ai::isolate::runner::{build_invocation, HostContext, InvocationOverrides};
use anyhow::{bail, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::path::PathBuf;

/// CLI toolkit for AI workflows, including isolated command execution.
#[derive(Debug, Parser)]
#[command(name = "ai", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run a configured command inside an isolated container restricted to a target directory
    #[command(disable_help_subcommand = true)]
    Isolate(IsolateArgs),
}

#[derive(Debug, Args)]
pub struct IsolateArgs {
    /// Path to configuration YAML file (default: ~/.config/ai/isolate.yaml)
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override the container backend (docker or bwrap)
    #[arg(long, value_enum)]
    pub backend: Option<BackendKind>,

    /// Ubuntu image version for the Docker backend (default: 26.04)
    #[arg(long, value_name = "VERSION")]
    pub ubuntu: Option<String>,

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

#[derive(Debug, Subcommand)]
pub enum ExternalCommand {
    #[command(external_subcommand)]
    Run(Vec<String>),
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
    let config = match args.config {
        Some(path) => load_config(&path)?,
        None => {
            let path = default_config_path(&ctx.home);
            if ensure_default_config(&path)? {
                eprintln!("Created default configuration at '{}'", path.display());
            }
            load_config(&path)?
        }
    };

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
    let overrides = InvocationOverrides {
        backend: args.backend,
        docker_image: args.ubuntu.as_deref().map(ubuntu_image).transpose()?,
    };
    let invocation = build_invocation(&config, cmd_name, user_args, &overrides, &ctx)?;

    if args.dry_run {
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    invocation.exec()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Isolate(args) => run_isolate(args),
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
        let Commands::Isolate(iso) = cli.command;
        assert_eq!(iso.dir, Some(PathBuf::from("/tmp/proj")));
        let Some(ExternalCommand::Run(args)) = iso.command else {
            panic!("expected external command");
        };
        assert_eq!(args, vec!["agy", "--help", "-p", "hello"]);
    }

    #[test]
    fn parses_isolate_flags_before_dir_and_command() {
        let cli = Cli::try_parse_from([
            "ai",
            "isolate",
            "--dry-run",
            "--backend",
            "bwrap",
            "--ubuntu",
            "24.04",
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
        let Commands::Isolate(iso) = cli.command;
        assert!(iso.dry_run);
        assert!(iso.config.is_none());
        assert_eq!(iso.backend, Some(BackendKind::Bwrap));
        assert_eq!(iso.ubuntu.as_deref(), Some("24.04"));
        assert_eq!(iso.dir, Some(PathBuf::from(".")));
        let Some(ExternalCommand::Run(args)) = iso.command else {
            panic!("expected external command");
        };
        assert_eq!(
            args,
            vec!["agy", "--version", "--dry-run", "--ubuntu", "22.04", "-c", "foo"]
        );
    }

    #[test]
    fn parses_isolate_list_without_dir_or_command() {
        let cli = Cli::try_parse_from(["ai", "isolate", "--list"]).unwrap();
        let Commands::Isolate(iso) = cli.command;
        assert!(iso.list);
        assert!(iso.dir.is_none());
        assert!(iso.command.is_none());
    }

    #[test]
    fn parses_help_and_version_flags() {
        let err_h = Cli::try_parse_from(["ai", "--help"]).unwrap_err();
        assert_eq!(err_h.kind(), ErrorKind::DisplayHelp);
        let err_v = Cli::try_parse_from(["ai", "--version"]).unwrap_err();
        assert_eq!(err_v.kind(), ErrorKind::DisplayVersion);
        let err_sub_h = Cli::try_parse_from(["ai", "isolate", "--help"]).unwrap_err();
        assert_eq!(err_sub_h.kind(), ErrorKind::DisplayHelp);
    }
}
