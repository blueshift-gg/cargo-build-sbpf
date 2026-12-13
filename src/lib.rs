//! Command-line options and output location shared by the SBPF build and
//! test binaries.

mod cli;
mod deploy;

pub use cli::{BuildOptions, SbpfArch};
pub use deploy::{
    cargo_arg_values, cargo_config_args, deploy_dir, metadata_command,
};
