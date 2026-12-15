use anyhow::{bail, Result};
use clap::{CommandFactory, Parser, Subcommand};
use isolate::config::{default_config_path, ensure_default_config, load_config, BackendKind};
use isolate::runner::{build_invocation, HostContext};
use std::path::PathBuf;

/// Run a configured command inside an isolated container limited to a directory.
#[derive(Debug, Parser)]
#[command(name = "isolate", version, about, disable_help_subcommand = true)]
pub struct Cli {
    /// Path to configuration YAML file (default: ~/.config/isolate/isolate.yaml)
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

#[derive(Debug, Subcommand)]
pub enum ExternalCommand {
    #[command(external_subcommand)]
    Run(Vec<String>),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let ctx = HostContext::from_current_env()?;
    let config = match cli.config {
        Some(path) => load_config(&path)?,
        None => {
            let path = default_config_path(&ctx.home);
            if ensure_default_config(&path)? {
                eprintln!("Created default configuration at '{}'", path.display());
            }
            load_config(&path)?
        }
    };

    if cli.list {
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

    let Some(dir) = cli.dir else {
        Cli::command().print_help()?;
        println!();
        bail!("missing DIR and COMMAND");
    };
    let Some(ExternalCommand::Run(command_and_args)) = cli.command else {
        Cli::command().print_help()?;
        println!();
        bail!("missing COMMAND");
    };
    let Some((cmd_name, user_args)) = command_and_args.split_first() else {
        bail!("missing COMMAND");
    };

    let ctx = ctx.with_workdir(&dir)?;
    let invocation = build_invocation(&config, cmd_name, user_args, cli.backend, &ctx)?;

    if cli.dry_run {
        println!("{}", invocation.format_shell_command());
        return Ok(());
    }

    invocation.exec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn parses_dir_and_command_with_hyphenated_subcommand_args() {
        let cli = Cli::try_parse_from(["isolate", "/tmp/proj", "agy", "--help", "-p", "hello"]).unwrap();
        assert_eq!(cli.dir, Some(PathBuf::from("/tmp/proj")));
        let Some(ExternalCommand::Run(args)) = cli.command else {
            panic!("expected external command");
        };
        assert_eq!(args, vec!["agy", "--help", "-p", "hello"]);
    }

    #[test]
    fn parses_isolate_flags_before_dir_and_command() {
        let cli = Cli::try_parse_from([
            "isolate",
            "--dry-run",
            "--backend",
            "bwrap",
            ".",
            "agy",
            "--version",
            "--dry-run",
            "-c",
            "foo",
        ])
        .unwrap();
        assert!(cli.dry_run);
        assert!(cli.config.is_none());
        assert_eq!(cli.backend, Some(BackendKind::Bwrap));
        assert_eq!(cli.dir, Some(PathBuf::from(".")));
        let Some(ExternalCommand::Run(args)) = cli.command else {
            panic!("expected external command");
        };
        assert_eq!(args, vec!["agy", "--version", "--dry-run", "-c", "foo"]);
    }

    #[test]
    fn parses_list_without_dir_or_command() {
        let cli = Cli::try_parse_from(["isolate", "--list"]).unwrap();
        assert!(cli.list);
        assert!(cli.dir.is_none());
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_isolate_help_and_version_before_command() {
        let err_h = Cli::try_parse_from(["isolate", "--help"]).unwrap_err();
        assert_eq!(err_h.kind(), ErrorKind::DisplayHelp);
        let err_v = Cli::try_parse_from(["isolate", "--version"]).unwrap_err();
        assert_eq!(err_v.kind(), ErrorKind::DisplayVersion);
    }
}
