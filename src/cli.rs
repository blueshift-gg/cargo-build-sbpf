//! Command-line support shared by the bundled binaries.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, IsTerminal as _},
    path::{Path, PathBuf},
    process::{ExitCode, ExitStatus},
};

use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use dialoguer::Confirm;

use crate::{build, deploy::deploy_dir_at, BuildError, ProgramArtifact};

use crate::build::setup::print_versions;
pub use crate::build::setup::setup;

/// Instruction set version for the program build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum SbpfArch {
    V0,
    #[default]
    V3,
}

impl SbpfArch {
    /// Returns the CLI and linker spelling of this architecture.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V0 => "v0",
            Self::V3 => "v3",
        }
    }
}

/// Options for building an SBPF program from Rust or the CLI.
#[derive(Clone, Debug, Args)]
pub struct BuildOptions {
    /// Directory from which Cargo runs and discovers project configuration.
    #[arg(skip = PathBuf::from("."))]
    pub working_dir: PathBuf,

    /// CLI only. Print the versions of cargo-build-sbpf, sbpf-linker and nightly Rust.
    #[clap(short = 'V', long)]
    pub version: bool,

    /// SBPF architecture to build for. Defaults to config, then `v3`.
    #[clap(long, value_enum, hide = true)]
    pub arch: Option<SbpfArch>,

    /// Dump the linked LLVM module and control-flow graphs into this directory.
    ///
    /// Relative paths are resolved from the build's working directory.
    #[clap(long, value_name = "DIR")]
    pub dump: Option<PathBuf>,

    /// Show the Cargo command and enable Cargo's verbose output.
    #[clap(short, long)]
    pub verbose: bool,

    /// Build in debug mode.
    #[clap(long)]
    pub debug: bool,

    #[doc(hidden)]
    #[clap(
        long = "simd-0460",
        hide = true,
        action = clap::ArgAction::SetTrue,
        default_value_t = false
    )]
    pub simd_0460: bool,

    /// Arguments passed directly to `cargo build`
    #[arg(last = true, value_name = "CARGO_ARGS")]
    pub cargo_args: Vec<OsString>,
}

impl BuildOptions {
    /// Creates release build options for the given working directory.
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self {
            working_dir: working_dir.into(),
            version: false,
            arch: None,
            dump: None,
            verbose: false,
            debug: false,
            simd_0460: false,
            cargo_args: Vec::new(),
        }
    }
}

/// Runs the build CLI, including setup prompts and deployment.
pub fn run_build(options: &BuildOptions) -> Result<ExitCode> {
    if options.version {
        print_versions();
        return Ok(ExitCode::SUCCESS);
    }

    let result = match build(options) {
        Err(BuildError::ToolchainUnavailable(problem)) => {
            if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
                bail!("{problem}\nRun `cargo build-sbpf setup`.");
            }

            eprintln!("{problem}");
            if !Confirm::new()
                .with_prompt("Run `cargo build-sbpf setup` now?")
                .default(true)
                .interact()
                .context("failed to request permission")?
            {
                bail!("Run `cargo build-sbpf setup` before building.");
            }
            setup()?;
            build(options)
        }
        result => result,
    };

    match result {
        Ok(output) => {
            let deploy = deploy_dir_at(
                &options.working_dir,
                OsStr::new("cargo"),
                &options.cargo_args,
            )?;
            refresh_deploy(deploy.as_std_path(), &output.programs)?;
            Ok(ExitCode::SUCCESS)
        }
        Err(BuildError::CargoFailed(status)) => Ok(child_exit(status)),
        Err(BuildError::Other(error)) => Err(error),
        Err(error) => Err(error.into()),
    }
}

/// Republishes Cargo's linked programs even when it reused a previous build.
fn refresh_deploy(deploy: &Path, programs: &[ProgramArtifact]) -> Result<()> {
    for program in programs {
        let so = &program.elf_path;
        fs::create_dir_all(deploy)
            .and_then(|()| {
                fs::copy(so, deploy.join(format!("{}.so", program.name)))
            })
            .with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    so.display(),
                    deploy.display()
                )
            })?;
    }
    Ok(())
}

/// Preserves a child's exit status when returning from a CLI entry point.
pub fn child_exit(status: ExitStatus) -> ExitCode {
    ExitCode::from(status.code().unwrap_or(1).try_into().unwrap_or(1))
}
