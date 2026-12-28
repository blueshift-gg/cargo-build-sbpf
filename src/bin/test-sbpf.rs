use std::{
    env,
    ffi::{OsStr, OsString},
    mem,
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

/// Configure the `test-sbpf` subcommand options.
fn cli_command() -> clap::Command {
    CargoCli::command().mut_subcommand("test-sbpf", |cmd| {
        cmd.mut_arg("cargo_args", |arg| {
            arg.last(false)
                .allow_hyphen_values(true)
                .value_name("CARGO_TEST_ARGS")
                .help("Arguments forwarded to `cargo test`")
        })
        .arg(
            clap::Arg::new("build_arg")
                .long("build-arg")
                .action(clap::ArgAction::Append)
                .allow_hyphen_values(true)
                .value_parser(clap::value_parser!(OsString))
                .value_name("ARG")
                .help(
                    "Extra argument forwarded only to the SBPF `cargo build`",
                ),
        )
        .arg(
            clap::Arg::new("test_args")
                .last(true)
                .action(clap::ArgAction::Append)
                .value_name("TEST_ARGS")
                .help("Arguments forwarded to the test binary"),
        )
    })
}

#[derive(Default)]
struct ScannedArgs {
    wrapper: Vec<OsString>,
    shared: Vec<OsString>,
    test: Vec<OsString>,
    test_binary: Option<Vec<OsString>>,
    workspace: bool,
    packages: Vec<String>,
    excluded: Vec<String>,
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

/// Classify pre-`--` args into wrapper options, shared build args, and test args.
fn scan_args(args: &[OsString]) -> ScannedArgs {
    let mut out = ScannedArgs::default();
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            out.test.push(arg.clone());
            continue;
        };

        // Scan long args (`--arg`).
        if let Some(long) = text.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, val)) => (name, Some(val)),
                None => (long, None),
            };
            match name {
                "debug-dump" | "arch" | "build-arg" => {
                    out.wrapper.push(arg.clone());
                    if inline.is_none() {
                        out.wrapper.extend(iter.next().cloned());
                    }
                }
                "debug" | "dump" | "simd-0460" | "version" | "help"
                | "verbose" => {
                    out.wrapper.push(arg.clone());
                }
                "package" => {
                    out.test.push(arg.clone());
                    out.shared.push(arg.clone());
                    if let Some(val) = inline {
                        out.packages.push(val.to_owned());
                    } else if let Some(next) =
                        iter.next_if(|v| !v.to_string_lossy().starts_with('-'))
                    {
                        out.test.push(next.clone());
                        out.shared.push(next.clone());
                        out.packages.extend(next.to_str().map(str::to_owned));
                    }
                }
                "exclude" | "features" | "jobs" | "manifest-path"
                | "target-dir" | "config" | "color" => {
                    out.test.push(arg.clone());
                    out.shared.push(arg.clone());
                    if let Some(val) = inline {
                        if name == "exclude" {
                            out.excluded.push(val.to_owned());
                        }
                    } else if let Some(next) = iter.next_if(|v| {
                        name == "jobs" || !v.to_string_lossy().starts_with('-')
                    }) {
                        out.test.push(next.clone());
                        out.shared.push(next.clone());
                        if name == "exclude" {
                            out.excluded
                                .extend(next.to_str().map(str::to_owned));
                        }
                    }
                }
                "workspace"
                | "all"
                | "all-features"
                | "no-default-features"
                | "lib"
                | "locked"
                | "offline"
                | "frozen"
                | "ignore-rust-version"
                | "quiet" => {
                    if matches!(name, "workspace" | "all") {
                        out.workspace = true;
                    }
                    out.test.push(arg.clone());
                    out.shared.push(arg.clone());
                }
                "target" | "profile" | "message-format" | "test" | "bin"
                | "example" | "bench" => {
                    out.test.push(arg.clone());
                    if inline.is_none() {
                        out.test.extend(
                            iter.next_if(|v| {
                                !v.to_string_lossy().starts_with('-')
                            })
                            .cloned(),
                        );
                    }
                }
                _ => out.test.push(arg.clone()),
            }
            continue;
        }

        // Scan short args (`-a`).
        if let Some(short) = text.strip_prefix('-').filter(|s| !s.is_empty()) {
            if matches!(short, "V" | "h") || short.bytes().all(|b| b == b'v') {
                out.wrapper.push(arg.clone());
                continue;
            }
            out.test.push(arg.clone());
            for (index, flag) in short.char_indices() {
                match flag {
                    'q' | 'v' => out.shared.push(format!("-{flag}").into()),
                    'p' | 'F' | 'j' | 'm' => {
                        let canonical = match flag {
                            'p' => "--package",
                            'F' => "--features",
                            'j' => "--jobs",
                            'm' => "--manifest-path",
                            _ => unreachable!(),
                        };
                        let attached = &short[index + flag.len_utf8()..];
                        if !attached.is_empty() {
                            let val =
                                attached.strip_prefix('=').unwrap_or(attached);
                            out.shared
                                .push(format!("{canonical}={val}").into());
                            if flag == 'p' {
                                out.packages.push(val.to_owned());
                            }
                        } else {
                            out.shared.push(canonical.into());
                            if let Some(next) = iter.next_if(|v| {
                                flag == 'j'
                                    || !v.to_string_lossy().starts_with('-')
                            }) {
                                out.test.push(next.clone());
                                out.shared.push(next.clone());
                                if flag == 'p' {
                                    out.packages.extend(
                                        next.to_str().map(str::to_owned),
                                    );
                                }
                            }
                        }
                        break;
                    }
                    'Z' => {
                        if short[index + flag.len_utf8()..].is_empty() {
                            out.test.extend(
                                iter.next_if(|v| {
                                    !v.to_string_lossy().starts_with('-')
                                })
                                .cloned(),
                            );
                        }
                        break;
                    }
                    _ => {}
                }
            }
            continue;
        }

        out.test.push(arg.clone());
    }
    out
}

/// Parse tool options, `cargo test` args, and optional post-`--` binary args.
fn parse_cli(
    raw_args: Vec<OsString>,
) -> clap::error::Result<(BuildOptions, ScannedArgs)> {
    let (before, test_binary) = split_args(raw_args);
    let prefix_len = before.len().min(2);
    let mut scanned = scan_args(&before[prefix_len..]);
    let mut clap_args = before[..prefix_len].to_vec();
    clap_args.extend(mem::take(&mut scanned.wrapper));

    let matches = cli_command().try_get_matches_from(clap_args)?;
    let extra_build_args: Vec<OsString> = matches
        .subcommand_matches("test-sbpf")
        .and_then(|m| m.get_many::<OsString>("build_arg"))
        .map(|vals| vals.cloned().collect())
        .unwrap_or_default();
    let CargoCli::TestSbpf(mut options) =
        CargoCli::from_arg_matches(&matches)?;
    options.cargo_args = scanned.shared.clone();
    for arg in extra_build_args {
        if !(arg == "--lib" && options.cargo_args.iter().any(|a| a == "--lib"))
        {
            options.cargo_args.push(arg);
        }
    }
    scanned.test_binary = test_binary;
    Ok((options, scanned))
}

fn main() -> Result<ExitCode> {
    let (options, scanned) =
        parse_cli(env::args_os().collect()).unwrap_or_else(|e| e.exit());
    let (status, deploy_dir) = cli::run_build_with_deploy_dir(&options)?;
    let Some(deploy_dir) = deploy_dir else {
        return Ok(status);
    };

    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let auto_features = test_sbf_features(&cargo, &scanned)?;
    let mut test = Command::new(&cargo);
    test.arg("test")
        .args(cargo_test_args(
            &auto_features,
            &scanned.test,
            scanned.test_binary.as_deref(),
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
    scanned: &ScannedArgs,
) -> Result<Vec<OsString>> {
    let metadata = metadata_command(cargo, &scanned.shared)
        .exec()
        .context("failed to read package metadata")?;
    // A package spec may carry a version, as in `name@1.0.0`.
    let named = |package: &Package, specs: &[String]| {
        specs
            .iter()
            .any(|spec| spec.split('@').next() == Some(package.name.as_str()))
    };
    let selected = if scanned.workspace {
        metadata
            .workspace_packages()
            .into_iter()
            .filter(|package| !named(package, &scanned.excluded))
            .collect()
    } else if !scanned.packages.is_empty() {
        metadata
            .workspace_packages()
            .into_iter()
            .filter(|package| named(package, &scanned.packages))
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parse(args: &[&str]) -> (BuildOptions, ScannedArgs) {
        let mut argv = vec!["cargo", "test-sbpf"];
        argv.extend_from_slice(args);
        parse_cli(os(&argv)).unwrap()
    }

    #[test]
    fn parses_cli_options_and_test_args() {
        let (opts, s) = parse(&["--", "--nocapture"]);
        assert!(opts.cargo_args.is_empty());
        assert!(s.test.is_empty());
        assert_eq!(s.test_binary, Some(os(&["--nocapture"])));

        let (opts, s) = parse(&[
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
            s.test,
            os(&["my_test", "-p", "alpha", "--features", "extra"])
        );
        assert_eq!(s.packages, ["alpha"]);
        assert_eq!(s.test_binary, Some(os(&["--exact", "--nocapture"])));

        let (_, s) = parse(&["--", "--help"]);
        assert!(s.test.is_empty());
        assert_eq!(s.test_binary, Some(os(&["--help"])));

        let (opts, s) =
            parse(&["--no-run", "--debug", "--dump", "--debug-dump", "dumps"]);
        assert!(opts.debug);
        assert!(opts.dump_elf);
        assert_eq!(opts.debug_dump.as_deref(), Some(Path::new("dumps")));
        assert_eq!(s.test, os(&["--no-run"]));
        assert_eq!(s.test_binary, None);

        let (opts, s) = parse(&[
            "--build-arg",
            "--lib",
            "--test",
            "integration",
            "--build-arg=--profile=release-small",
        ]);
        assert_eq!(opts.cargo_args, os(&["--lib", "--profile=release-small"]));
        assert_eq!(s.test, os(&["--test", "integration"]));

        let (opts, s) = parse(&["--lib", "--build-arg", "--lib"]);
        assert_eq!(opts.cargo_args, os(&["--lib"]));
        assert_eq!(s.test, os(&["--lib"]));

        let (opts, s) = parse(&["--no-run", "-vv"]);
        assert_eq!(opts.verbose, 2);
        assert_eq!(s.test, os(&["--no-run"]));

        let (_, s) = parse(&["--", "--foo", "--", "--bar"]);
        assert_eq!(s.test_binary, Some(os(&["--foo", "--", "--bar"])));
    }

    #[test]
    fn only_shared_options_reach_sbpf_build() {
        let scanned = scan_args(&os(&[
            "-vpmy-program",
            "-m=program/Cargo.toml",
            "-m==program/Cargo.toml",
            "-m=-foo/Cargo.toml",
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
        ]));
        assert_eq!(
            scanned.shared,
            os(&[
                "-v",
                "--package=my-program",
                "--manifest-path=program/Cargo.toml",
                "--manifest-path==program/Cargo.toml",
                "--manifest-path=-foo/Cargo.toml",
                "--jobs",
                "-1",
                "--features",
                "extra",
                "--exclude",
                "other",
            ])
        );
        assert_eq!(scanned.packages, ["my-program"]);
        assert_eq!(scanned.excluded, ["other"]);
    }

    #[test]
    fn build_only_args_reach_sbpf_build() {
        let (opts, s) = parse(&[
            "--build-arg=--manifest-path=program/Cargo.toml",
            "--build-arg=--offline",
            "--build-arg=--config=build.jobs=1",
        ]);
        assert_eq!(
            opts.cargo_args,
            os(&[
                "--manifest-path=program/Cargo.toml",
                "--offline",
                "--config=build.jobs=1",
            ])
        );
        assert!(s.shared.is_empty());
        assert!(s.test.is_empty());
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
