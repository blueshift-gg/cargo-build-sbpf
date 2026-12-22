use std::{
    ffi::{OsStr, OsString},
    path::{self, Path},
};

use anyhow::{Context, Result};
use cargo_metadata::{camino::Utf8PathBuf, MetadataCommand};

use crate::build::selected_nightly;

/// Where programs go: `deploy` in Cargo's target directory, as with
/// `cargo build-sbf`. A `--target-dir` passed to Cargo wins over the one
/// `cargo metadata` reports.
pub fn deploy_dir(
    cargo: &OsStr,
    cargo_args: &[OsString],
) -> Result<Utf8PathBuf> {
    deploy_dir_at(Path::new("."), cargo, cargo_args, None)
}

pub(crate) fn deploy_dir_at(
    working_dir: &Path,
    cargo: &OsStr,
    cargo_args: &[OsString],
    toolchain: Option<&str>,
) -> Result<Utf8PathBuf> {
    if let Some(dir) = cargo_arg_values(cargo_args, "--target-dir").next() {
        let dir =
            Utf8PathBuf::try_from(path::absolute(working_dir.join(dir))?)?;
        return Ok(dir.join("deploy"));
    }
    let resolved;
    let toolchain = match toolchain {
        Some(toolchain) => toolchain,
        None => {
            resolved = selected_nightly(working_dir)?;
            &resolved
        }
    };
    let mut metadata = metadata_command(cargo, cargo_args);
    metadata
        .current_dir(working_dir)
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS");
    let target = metadata
        .exec()
        .context("failed to locate Cargo's target directory")?
        .target_directory;
    Ok(target.join("deploy"))
}

/// Read Cargo's workspace metadata using the same manifest and config as the caller.
pub fn metadata_command(
    cargo: &OsStr,
    cargo_args: &[OsString],
) -> MetadataCommand {
    let mut metadata = MetadataCommand::new();
    metadata.cargo_path(cargo).no_deps();
    if let Some(manifest) =
        cargo_arg_values(cargo_args, "--manifest-path").next()
    {
        metadata.manifest_path(manifest);
    }
    metadata.other_options(cargo_config_args(cargo_args));
    metadata
}

/// Forward Cargo configuration and offline mode to metadata and config lookups.
/// `--frozen` also requires a lockfile, which a generated builtins package
/// may not have yet.
pub fn cargo_config_args(cargo_args: &[OsString]) -> Vec<String> {
    let mut config = Vec::new();
    let mut args = cargo_args.iter().take_while(|arg| *arg != "--");
    while let Some(arg) = args.next().and_then(|arg| arg.to_str()) {
        match arg {
            "--offline" | "--frozen" => config.push("--offline".to_owned()),
            "--config" => config.extend(
                args.next()
                    .and_then(|value| value.to_str())
                    .map(|value| format!("--config={value}")),
            ),
            _ if arg.starts_with("--config=") => config.push(arg.to_owned()),
            _ => {}
        }
    }
    config
}

/// The values of `--name value` or `--name=value` before the separator.
pub fn cargo_arg_values<'a>(
    args: &'a [OsString],
    name: &'a str,
) -> impl Iterator<Item = OsString> + 'a {
    let mut args = args.iter().take_while(|arg| *arg != "--");
    std::iter::from_fn(move || {
        while let Some(arg) = args.next() {
            if arg == name {
                return args.next().cloned();
            }
            if let Some(value) = arg
                .to_str()
                .and_then(|arg| arg.strip_prefix(name)?.strip_prefix('='))
            {
                return Some(value.into());
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cargo_args_in_both_forms_before_the_separator() {
        let args = |args: &[&str]| args.iter().map(OsString::from).collect();
        let dir = |values: Vec<OsString>| {
            cargo_arg_values(&values, "--target-dir").next()
        };

        assert_eq!(dir(args(&["--target-dir", "out"])), Some("out".into()));
        assert_eq!(
            dir(args(&["-p", "x", "--target-dir=out"])),
            Some("out".into())
        );
        assert_eq!(dir(args(&["--target-dirs=out"])), None);
        assert_eq!(dir(args(&["--", "--target-dir", "out"])), None);
        assert_eq!(dir(args(&["--target-dir"])), None);
    }

    #[test]
    fn forwards_manifest_and_multiple_configs_to_metadata() {
        let args = [
            "--config",
            "build.target-dir='custom'",
            "--manifest-path=member/Cargo.toml",
            "--config=extra.toml",
            "--",
            "--config=ignored.toml",
        ]
        .map(OsString::from);

        let command =
            metadata_command(OsStr::new("cargo"), &args).cargo_command();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--manifest-path",
                "member/Cargo.toml",
                "--config=build.target-dir='custom'",
                "--config=extra.toml",
            ]
            .map(OsStr::new),
        );
    }
}
