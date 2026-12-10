use std::process::ExitCode;

use anyhow::Result;
use cargo_build_sbpf::{cli, BuildOptions};
use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "cargo", bin_name = "cargo")]
enum CargoCli {
    BuildSbpf(CommandLine),
}

#[derive(Debug, clap::Args)]
#[command(
    about = "Build an SBPF program with Rust nightly",
    args_conflicts_with_subcommands = true
)]
struct CommandLine {
    #[command(subcommand)]
    action: Option<Action>,

    #[command(flatten)]
    options: BuildOptions,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Install or update the nightly toolchain and sbpf-linker this version
    /// needs
    Setup,
}

fn main() -> Result<ExitCode> {
    let CargoCli::BuildSbpf(CommandLine { action, options }) =
        CargoCli::parse();

    if let Some(Action::Setup) = action {
        cli::setup()?;
        return Ok(ExitCode::SUCCESS);
    }

    cli::run_build(&options)
}
