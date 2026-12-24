use std::{
    env,
    ffi::{OsStr, OsString},
    process::{Command, ExitCode},
};

use anyhow::{Context, Result};
use cargo_build_sbpf::{cli, metadata_command, BuildOptions};
use cargo_metadata::Package;
use clap::{CommandFactory, FromArgMatches, Parser};

#[derive(Parser)]
#[command(name = "cargo", bin_name = "cargo")]
enum CargoCli {
    /// Build an SBPF program and run its host tests.
    TestSbpf(BuildOptions),
}

/// Configure the `test-sbpf` subcommand to accept `cargo test` and binary args.
fn cli_command() -> clap::Command {
    CargoCli::command().mut_subcommand("test-sbpf", |cmd| {
        cmd.mut_arg("cargo_args", |arg| {
            arg.last(false)
                .allow_hyphen_values(true)
                .value_name("CARGO_TEST_ARGS")
                .help("Arguments forwarded to `cargo test`")
        })
        .arg(
            clap::Arg::new("test_args")
                .last(true)
                .action(clap::ArgAction::Append)
                .value_name("TEST_ARGS")
                .help("Arguments forwarded to the test binary"),
        )
    })
}

/// Split raw CLI arguments on the first `--` separating test binary args.
fn split_args(args: Vec<OsString>) -> (Vec<OsString>, Option<Vec<OsString>>) {
    match args.iter().position(|arg| arg == "--") {
        Some(index) => {
            let mut before = args;
            let after = before.split_off(index + 1);
            before.pop();
            (before, Some(after))
        }
        None => (args, None),
    }
}

/// Parse tool options, `cargo test` args, and optional post-`--` binary args.
fn parse_cli(
    raw_args: Vec<OsString>,
) -> clap::error::Result<(BuildOptions, Vec<OsString>, Option<Vec<OsString>>)>
{
    let (before, after) = split_args(raw_args);
    let matches = cli_command().try_get_matches_from(before)?;
    let CargoCli::TestSbpf(mut options) =
        CargoCli::from_arg_matches(&matches)?;
    let test_args = std::mem::take(&mut options.cargo_args);
    options.cargo_args = cargo_build_args(&test_args);
    Ok((options, test_args, after))
}

fn main() -> Result<ExitCode> {
    let (options, test_args, test_binary_args) =
        parse_cli(env::args_os().collect()).unwrap_or_else(|e| e.exit());
    let (status, deploy_dir) = cli::run_build_with_deploy_dir(&options)?;
    let Some(deploy_dir) = deploy_dir else {
        return Ok(status);
    };

    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let auto_features = test_sbf_features(&cargo, &options.cargo_args)?;
    let mut test = Command::new(&cargo);
    test.arg("test")
        .args(cargo_test_args(
            &auto_features,
            &test_args,
            test_binary_args.as_deref(),
            options.verbose,
        ))
        .env("SBF_OUT_DIR", deploy_dir);
    Ok(cli::child_exit(test.status().context("failed to run cargo test")?))
}

/// Build the argument list passed to `cargo test`.
fn cargo_test_args(
    auto_features: &[OsString],
    test_args: &[OsString],
    test_binary_args: Option<&[OsString]>,
    verbose: u8,
) -> Vec<OsString> {
    let mut args = Vec::new();
    args.extend(auto_features.iter().cloned());
    for _ in 0..verbose {
        args.push("--verbose".into());
    }
    args.extend(test_args.iter().cloned());
    if let Some(binary_args) = test_binary_args {
        args.push("--".into());
        args.extend(binary_args.iter().cloned());
    }
    args
}

/// Enable the test features declared by the packages Cargo will test.
fn test_sbf_features(
    cargo: &OsStr,
    host_args: &[OsString],
) -> Result<Vec<OsString>> {
    let mut workspace = false;
    let mut packages = Vec::new();
    let mut excluded = Vec::new();
    let mut args = host_args.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(name, value)| (name, Some(value)));
        match flag {
            "--workspace" | "--all" => workspace = true,
            "--package" | "-p" => {
                packages.extend(inline.or_else(|| args.next()))
            }
            "--exclude" => excluded.extend(inline.or_else(|| args.next())),
            "--config" | "--manifest-path" | "--target-dir" | "--features"
            | "--jobs" | "--color" | "-F" | "-j" | "-m"
                if inline.is_none() =>
            {
                args.next();
            }
            _ if arg.starts_with("-p") => {
                packages.push(arg[2..].trim_start_matches('='));
            }
            _ => {}
        }
    }

    let metadata = metadata_command(cargo, host_args)
        .exec()
        .context("failed to read package metadata")?;
    // A package spec may carry a version, as in `name@1.0.0`.
    let named = |package: &Package, specs: &[&str]| {
        specs
            .iter()
            .any(|spec| spec.split('@').next() == Some(package.name.as_str()))
    };
    let selected = if workspace {
        metadata
            .workspace_packages()
            .into_iter()
            .filter(|package| !named(package, &excluded))
            .collect()
    } else if !packages.is_empty() {
        metadata
            .workspace_packages()
            .into_iter()
            .filter(|package| named(package, &packages))
            .collect()
    } else {
        metadata.workspace_default_packages()
    };

    let mut features = Vec::new();
    for package in selected {
        for feature in ["test-sbf", "test-bpf"] {
            if package.features.contains_key(feature) {
                features.push("--features".into());
                features.push(format!("{}/{feature}", package.name).into());
            }
        }
    }
    Ok(features)
}

/// Extract Cargo options shared between `cargo build-sbpf` and `cargo test`.
fn cargo_build_args(args: &[OsString]) -> Vec<OsString> {
    let mut build_args = Vec::new();
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let Some(arg_text) = arg.to_str() else {
            continue;
        };
        if let Some(long) = arg_text.strip_prefix("--") {
            let (name, inline_value) = match long.split_once('=') {
                Some((name, _)) => (name, true),
                None => (long, false),
            };
            match name {
                "package" => {
                    build_args.push(arg.clone());
                    if !inline_value {
                        build_args.extend(
                            args.next_if(|v| {
                                !v.to_string_lossy().starts_with('-')
                            })
                            .cloned(),
                        );
                    }
                }
                "exclude" | "features" | "jobs" | "manifest-path"
                | "target-dir" | "config" | "color" => {
                    build_args.push(arg.clone());
                    if !inline_value {
                        build_args.extend(args.next().cloned());
                    }
                }
                "workspace"
                | "all"
                | "all-features"
                | "no-default-features"
                | "locked"
                | "offline"
                | "frozen"
                | "ignore-rust-version"
                | "quiet"
                | "verbose" => {
                    build_args.push(arg.clone());
                }
                "target" | "profile" | "message-format" | "test" | "bin"
                | "example" | "bench"
                    if !inline_value =>
                {
                    args.next_if(|v| !v.to_string_lossy().starts_with('-'));
                }
                _ => {}
            }
            continue;
        }

        if let Some(short) = arg_text.strip_prefix('-') {
            for (index, flag) in short.char_indices() {
                match flag {
                    'q' | 'v' => build_args.push(format!("-{flag}").into()),
                    'p' | 'F' | 'j' | 'm' => {
                        let canonical = match flag {
                            'p' => "--package",
                            'F' => "--features",
                            'j' => "--jobs",
                            'm' => "--manifest-path",
                            _ => unreachable!(),
                        };
                        let attached = &short[index + flag.len_utf8()..];
                        build_args.push(canonical.into());
                        if !attached.is_empty() {
                            build_args
                                .push(attached.trim_start_matches('=').into());
                        } else if flag == 'p' {
                            build_args.extend(
                                args.next_if(|v| {
                                    !v.to_string_lossy().starts_with('-')
                                })
                                .cloned(),
                            );
                        } else {
                            build_args.extend(args.next().cloned());
                        }
                        break;
                    }
                    'Z' => {
                        if short[index + flag.len_utf8()..].is_empty() {
                            args.next();
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    build_args
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parse(
        args: &[&str],
    ) -> (BuildOptions, Vec<OsString>, Option<Vec<OsString>>) {
        let mut argv = vec!["cargo", "test-sbpf"];
        argv.extend_from_slice(args);
        parse_cli(os(&argv)).unwrap()
    }

    #[test]
    fn parses_cli_options_and_test_args() {
        let (opts, test_args, bin_args) = parse(&["--", "--nocapture"]);
        assert!(opts.cargo_args.is_empty());
        assert!(test_args.is_empty());
        assert_eq!(bin_args, Some(os(&["--nocapture"])));

        let (opts, test_args, bin_args) = parse(&[
            "--debug",
            "--dump",
            "--debug-dump",
            "dumps",
            "my_test",
            "-p",
            "alpha",
            "--features",
            "extra",
            "--",
            "--exact",
            "--nocapture",
        ]);
        assert!(opts.debug);
        assert!(opts.dump_elf);
        assert_eq!(opts.debug_dump.as_deref(), Some(Path::new("dumps")));
        assert_eq!(
            opts.cargo_args,
            os(&["--package", "alpha", "--features", "extra"])
        );
        assert_eq!(
            test_args,
            os(&["my_test", "-p", "alpha", "--features", "extra"])
        );
        assert_eq!(bin_args, Some(os(&["--exact", "--nocapture"])));

        let (_, test_args, bin_args) = parse(&["--", "--help"]);
        assert!(test_args.is_empty());
        assert_eq!(bin_args, Some(os(&["--help"])));

        let (opts, _, _) = parse(&["-vv", "--no-run"]);
        assert_eq!(opts.verbose, 2);

        let (_, _, bin_args) = parse(&["--", "--foo", "--", "--bar"]);
        assert_eq!(bin_args, Some(os(&["--foo", "--", "--bar"])));
    }

    #[test]
    fn only_shared_options_reach_sbpf_build() {
        let args = os(&[
            "-vpmy-program",
            "-m=program/Cargo.toml",
            "-j",
            "-1",
            "--features",
            "extra",
            "--exclude",
            "other",
            "--target",
            "host-tuple",
            "--test",
            "integration",
            "--no-run",
            "--release",
            "--profile",
            "test",
            "my_test",
        ]);
        let expected = os(&[
            "-v",
            "--package",
            "my-program",
            "--manifest-path",
            "program/Cargo.toml",
            "--jobs",
            "-1",
            "--features",
            "extra",
            "--exclude",
            "other",
        ]);
        assert_eq!(cargo_build_args(&args), expected);
    }

    #[test]
    fn builds_cargo_test_args() {
        let args = cargo_test_args(
            &os(&["--features", "alpha/test-sbpf"]),
            &os(&["--test", "integration", "my_test"]),
            Some(&os(&["--nocapture"])),
            2,
        );
        assert_eq!(
            args,
            os(&[
                "--features",
                "alpha/test-sbpf",
                "--verbose",
                "--verbose",
                "--test",
                "integration",
                "my_test",
                "--",
                "--nocapture",
            ])
        );
    }
}
