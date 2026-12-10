use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Command, ExitCode, Stdio},
};

use anyhow::{bail, Context, Result};
use cargo_build_sbpf::{BuildOptions, SbpfArch};
use cargo_metadata::{
    camino::Utf8PathBuf, Message, MetadataCommand, TargetKind,
};
use clap::Parser;
use toml_edit::Array;

mod build;

use build::{
    builtins,
    config::{forwarded_profile, BuildConfig},
    setup,
};

const SOLANA_COMPILER_BUILTINS_SYMBOLS: &str = concat!(
    "__multi3,__udivti3,__umodti3,",
    "__adddf3,__subdf3,__negdf2,__muldf3,__divdf3,",
    "__floatundidf,__fixunsdfdi,__gedf2,__gtdf2",
);

const TARGET_RUSTFLAGS: &str = "CARGO_TARGET_BPFEL_UNKNOWN_NONE_RUSTFLAGS";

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

fn env_flag(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("invalid {name}")),
    }
}

fn extra_rustflags(
    encoded: Option<&str>,
    plain: Option<&str>,
    target: Option<&str>,
) -> Vec<String> {
    let mut flags: Vec<String> = target
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if let Some(encoded) = encoded {
        // An explicitly empty encoded value still takes precedence over RUSTFLAGS.
        if !encoded.is_empty() {
            flags.extend(encoded.split('\x1f').map(str::to_owned));
        }
    } else if let Some(plain) = plain {
        flags.extend(plain.split_whitespace().map(str::to_owned));
    }
    flags
}

fn append_rustflags(command: &mut Command, flags: &[String]) {
    if !flags.is_empty() {
        let flags: Array = flags.iter().map(String::as_str).collect();
        command
            .arg("--config")
            .arg(format!("target.bpfel-unknown-none.rustflags={flags}"));
    }
}

/// Whether Cargo's message format was explicitly selected. Deploy refresh
/// requires JSON compiler-artifact messages, so human-only formats cannot be
/// forwarded.
fn forwarded_json_message_format(cargo_args: &[OsString]) -> Result<bool> {
    let mut args = cargo_args.iter();
    let mut found = false;
    while let Some(arg) = args.next() {
        let value = if arg == OsStr::new("--message-format") {
            args.next()
                .context("--message-format requires a value")?
                .to_str()
                .context("--message-format must be valid UTF-8")?
        } else {
            let Some(value) = arg
                .to_str()
                .and_then(|arg| arg.strip_prefix("--message-format="))
            else {
                continue;
            };
            value
        };

        found = true;
        if !value.starts_with("json") {
            bail!(
                "--message-format={value} is not supported. If you have a use case, please submit an issue. Thanks!"
            );
        }
    }
    Ok(found)
}

fn main() -> Result<ExitCode> {
    let CargoCli::BuildSbpf(CommandLine {
        action,
        options:
            BuildOptions {
                version,
                arch,
                dump,
                verbose,
                debug,
                simd_0460,
                cargo_args,
            },
    }) = CargoCli::parse();

    if let Some(Action::Setup) = action {
        setup::setup()?;
        return Ok(ExitCode::SUCCESS);
    }

    if version {
        setup::print_versions();
        return Ok(ExitCode::SUCCESS);
    }
    let message_format = forwarded_json_message_format(&cargo_args)?;
    let extra_flags = extra_rustflags(
        env_flag("CARGO_ENCODED_RUSTFLAGS")?.as_deref(),
        env_flag("RUSTFLAGS")?.as_deref(),
        env_flag(TARGET_RUSTFLAGS)?.as_deref(),
    );
    // Neither the application nor the compiler-builtins build should inherit
    // global flags that bypass their target-specific configuration.
    env::remove_var("CARGO_ENCODED_RUSTFLAGS");
    env::remove_var("RUSTFLAGS");

    // These global rustflags must not be present by this point, they are
    // either absent or removed.
    assert!(env::var_os("RUSTFLAGS").is_none());
    assert!(env::var_os("CARGO_ENCODED_RUSTFLAGS").is_none());

    let (build_config, cargo_config) =
        BuildConfig::load(arch, simd_0460, debug)?;
    let cargo = OsString::from("cargo");
    let linker_dir = setup::ensure()?;
    // The toolchain owns the compiler builtins: it builds and caches them
    // itself and passes the artifact to the linker. They are deliberately not
    // in the application's Cargo dependency graph.
    let compiler_builtins =
        builtins::ensure(&cargo, &build_config, &cargo_args)?;
    let [pre_link_flag, pre_link_arg] =
        builtins::pre_link_args(&compiler_builtins);

    let stack_size = build_config.stack_size();
    let (arch, cpu) = match build_config.arch {
        SbpfArch::V0 => ("v0", "v2"),
        SbpfArch::V3 => ("v3", "v4"),
    };

    macro_rules! rustflags {
        ($($codegen_flag:expr),+; $($rustc_flag:expr),+ $(,)?) => {{
            let mut flags = Vec::new();
            $(
                flags.push("-C".to_string());
                flags.push(($codegen_flag).to_string());
            )+
            $(
                flags.push(($rustc_flag).to_string());
            )+
            flags
        }};
    }

    let mut rustflags = rustflags!(
        "linker=sbpf-linker",
        "panic=abort",
        "relocation-model=static",
        format!("link-arg=--export={SOLANA_COMPILER_BUILTINS_SYMBOLS}"),
        format!("link-arg=--llvm-args=-bpf-stack-size={stack_size}"),
        "link-arg=--llvm-args=--bpf-max-stores-per-memfunc=5",
        "link-arg=--llvm-args=--disable-gotox",
        "link-arg=--llvm-args=--disable-ldsx",
        "link-arg=--llvm-args=--disable-movsx",
        "link-arg=--llvm-args=--disable-bswap",
        "link-arg=--llvm-args=--disable-gotol",
        format!("target-cpu={cpu}");
        pre_link_flag.to_string_lossy(),
        pre_link_arg.to_string_lossy(),
        // Code is generated in the linker. This comes before the
        // `--cpu-features` rustc derives from `-C target-feature` and before
        // any `-C link-arg`, and sbpf-linker lets a later setting of a feature
        // override it, so the project can still opt out.
        "-Z",
        "pre-link-arg=--cpu-features=+allows-misaligned-mem-access",
        "--cfg=target_os=\"solana\"",
        "--cfg=target_feature=\"static-syscalls\"",
        "-A",
        "explicit_builtin_cfgs_in_flags",
    );
    if !cargo_config.as_ref().is_some_and(|config| config.has_arch) {
        rustflags.extend(["-C".into(), format!("link-arg=--arch={arch}")]);
    }
    if let Some(path) = dump {
        rustflags.extend(dump_rustflags(&path)?);
    }
    if debug {
        rustflags.extend(["-C".into(), "link-arg=--btf".into()]);
    }
    if let Some(config) = cargo_config {
        eprintln!("using Cargo config at {}", config.path.display());
    }

    let mut command = Command::new(&cargo);
    let mut paths = vec![linker_dir];
    if let Some(path) = env::var_os("PATH") {
        paths.extend(env::split_paths(&path));
    }
    command.env("PATH", env::join_paths(paths)?);
    command.arg("+nightly").arg("build");
    let profile = forwarded_profile(&cargo_args);
    if !debug && profile.is_none() {
        command.arg("--release");
    }
    command
        .arg("--target")
        .arg("bpfel-unknown-none")
        .arg("-Z")
        .arg("build-std=core,alloc")
        // Cargo merges these after any rustflags from Cargo config, and before
        // any `--config` passed through below.
        .arg("--config")
        .arg(format!(
            "target.bpfel-unknown-none.rustflags={}",
            rustflags.into_iter().collect::<Array>()
        ))
        .arg("--config")
        .arg(match &profile {
            Some(profile) => format!("profile.{profile}.lto=\"off\""),
            None => build_config.lto_config(),
        });
    command.args(&cargo_args);
    if verbose {
        command.arg("--verbose");
    }
    // Cargo's reports of the programs it built or reused are how
    // `target/deploy` is refreshed afterwards. Cargo takes only one
    // `--message-format`, so one passed through wins, and its output is
    // echoed.
    if !message_format {
        command.arg("--message-format=json-render-diagnostics");
    }
    command.stdout(Stdio::piped());
    command.env_remove(TARGET_RUSTFLAGS);
    append_rustflags(&mut command, &extra_flags);

    if verbose {
        let display_arg = |arg: &OsStr| {
            let arg = arg.to_string_lossy();
            if !arg.is_empty()
                && arg.chars().all(|character| {
                    character.is_ascii_alphanumeric()
                        || matches!(
                            character,
                            '-' | '_' | '.' | '/' | '=' | '+' | ':' | ','
                        )
                })
            {
                arg.into_owned()
            } else {
                format!("{arg:?}")
            }
        };
        eprintln!(
            "running: {}",
            std::iter::once(command.get_program())
                .chain(command.get_args())
                .map(display_arg)
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    let mut child = command.spawn()?;
    let stdout =
        child.stdout.take().context("failed to pipe cargo's stdout")?;
    let mut programs = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if message_format {
            println!("{line}");
        }
        if let Ok(Message::CompilerArtifact(artifact)) =
            serde_json::from_str(&line)
        {
            if artifact.target.is_kind(TargetKind::CDyLib) {
                programs.extend(
                    artifact
                        .filenames
                        .into_iter()
                        .filter(|file| file.extension() == Some("so"))
                        .map(|so| (artifact.manifest_path.clone(), so)),
                );
            }
        }
    }
    let status = child.wait()?;
    if status.success() {
        refresh_deploy(&cargo, &programs)?;
    }
    Ok(ExitCode::from(status.code().unwrap_or(1).try_into().unwrap_or(1)))
}

/// The linker flags for `--dump`. The linker runs in the directory Cargo
/// runs rustc in, the workspace root, so a relative directory is resolved
/// against the directory the command was run from first.
fn dump_rustflags(dir: &Path) -> Result<[String; 4]> {
    let dir = std::path::absolute(dir).with_context(|| {
        format!("invalid --dump directory {}", dir.display())
    })?;
    Ok([
        "-C".into(),
        format!("link-arg=--dump-module={}", dir.display()),
        "-C".into(),
        format!("link-arg=--dump-cfg-dir={}", dir.display()),
    ])
}

/// Copies each program Cargo just built or reused to
/// `<workspace>/target/deploy/<name>.so`, the file sbpf-linker writes when it
/// links. Cargo reuses a build without linking when its configuration was
/// built before, so without this, switching back to, say, the other `--arch`
/// leaves `target/deploy` with whatever was linked last.
fn refresh_deploy(
    cargo: &OsStr,
    programs: &[(Utf8PathBuf, Utf8PathBuf)],
) -> Result<()> {
    for (manifest, so) in programs {
        let workspace = MetadataCommand::new()
            .cargo_path(cargo)
            .env("RUSTUP_TOOLCHAIN", "nightly")
            .manifest_path(manifest)
            .no_deps()
            .exec()
            .with_context(|| {
                format!("failed to locate the workspace of {manifest}")
            })?
            .workspace_root;
        let deploy = workspace.join("target/deploy");
        let name = so.file_name().context("program without a file name")?;
        let name = name.strip_prefix("lib").unwrap_or(name);
        fs::create_dir_all(&deploy)
            .and_then(|()| fs::copy(so, deploy.join(name)))
            .with_context(|| format!("failed to copy {so} to {deploy}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_directory_is_relative_to_the_current_directory() {
        let expected = env::current_dir().unwrap().join("dumps");
        let flags = dump_rustflags(Path::new("dumps")).unwrap();
        assert_eq!(
            flags[1],
            format!("link-arg=--dump-module={}", expected.display())
        );
        assert_eq!(
            flags[3],
            format!("link-arg=--dump-cfg-dir={}", expected.display())
        );
    }

    #[test]
    fn message_format_must_report_artifacts() {
        assert!(!forwarded_json_message_format(&[]).unwrap());
        assert!(forwarded_json_message_format(&[
            "--message-format=json".into()
        ])
        .unwrap());
        assert!(forwarded_json_message_format(&[
            "--message-format".into(),
            "json-diagnostic-short".into(),
        ])
        .unwrap());

        for args in [
            vec![OsString::from("--message-format=human")],
            vec![OsString::from("--message-format"), OsString::from("short")],
        ] {
            let error =
                forwarded_json_message_format(&args).unwrap_err().to_string();
            assert!(error.contains("is not supported"));
            assert!(error.contains("please submit an issue"));
        }
        assert!(forwarded_json_message_format(&["--message-format".into()])
            .is_err());
    }
}
