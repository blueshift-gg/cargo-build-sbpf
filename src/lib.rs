//! Build Solana SBPF programs with upstream nightly Rust.

mod build;
#[doc(hidden)]
pub mod cli;
mod deploy;

pub use build::{build, BuildError, BuildOutput, ProgramArtifact};
pub use cli::{BuildOptions, SbpfArch};
pub use deploy::{
    cargo_arg_values, cargo_config_args, deploy_dir, metadata_command,
};
