mod builtins;
mod config;
pub(crate) mod setup;

use std::{
    collections::HashSet,
    env,
    error::Error,
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    path::{self, Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

use anyhow::{bail, Context, Result};
use cargo_metadata::{Message, MetadataCommand, TargetKind};
use rustc_version::Channel;
use toml_edit::Array;

use crate::{BuildOptions, SbpfArch};

use self::config::{forwarded_profile, BuildConfig};

const SOLANA_COMPILER_BUILTINS_SYMBOLS: &str = concat!(
    "__multi3,__udivti3,__umodti3,",
    "__adddf3,__subdf3,__negdf2,__muldf3,__divdf3,",
    "__floatundidf,__fixunsdfdi,__gedf2,__gtdf2",
);

const BPFEL_TARGET: &str = "bpfel-unknown-none";
const TARGET_RUSTFLAGS: &str = "CARGO_TARGET_BPFEL_UNKNOWN_NONE_RUSTFLAGS";
const RUSTC_NO_VECTORIZATION: [&str; 4] =
    ["-C", "no-vectorize-slp", "-C", "no-vectorize-loops"];

/// Artifacts produced or reused by a successful build.
#[derive(Debug)]
pub struct BuildOutput {
    /// SBPF program artifacts for Cargo's selected program library targets.
    pub programs: Vec<ProgramArtifact>,
}

/// A linked SBPF program.
#[derive(Debug)]
pub struct ProgramArtifact {
    /// Program name used for deployment, without the file extension.
    pub name: String,
    /// Absolute path of the Cargo.toml that owns the program.
    pub manifest_path: PathBuf,
    /// Absolute path of the linked ELF in Cargo's build output.
    pub elf_path: PathBuf,
}

/// An error from building an SBPF program.
#[derive(Debug)]
pub enum BuildError {
    /// An installed tool is missing, incompatible, or unusable.
    ToolchainUnavailable(String),
    /// The program's Cargo build exited unsuccessfully.
    CargoFailed(ExitStatus),
    /// An error preparing the build or collecting its output.
    Other(anyhow::Error),
}

impl fmt::Display for BuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolchainUnavailable(problem) => {
                formatter.write_str(problem)
            }
            Self::CargoFailed(status) => {
                write!(formatter, "Cargo build failed with {status}")
            }
            Self::Other(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl Error for BuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Other(error) => error.source(),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for BuildError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Builds the selected packages and returns the linked SBPF programs.
///
/// Requires a compatible nightly toolchain, Rust standard library sources,
/// and sbpf-linker.
/// Honors Rustup's nightly selection for `options.working_dir`, including
/// an inherited `RUSTUP_TOOLCHAIN`. Stable and beta select rolling nightly.
/// Diagnostics are streamed as Cargo runs. An explicit JSON message format
/// also forwards Cargo's stdout. By default, the caller publishes the
/// returned ELF files.
///
/// # Example
///
/// ```no_run
/// use cargo_build_sbpf::{build, BuildOptions};
///
/// # fn main() -> Result<(), cargo_build_sbpf::BuildError> {
/// let mut options = BuildOptions::new("program");
/// options.cargo_args.extend(["--features".into(), "my-feature".into()]);
/// for program in build(&options)?.programs {
///     println!("{}", program.elf_path.display());
/// }
/// # Ok(())
/// # }
/// ```
pub fn build(options: &BuildOptions) -> Result<BuildOutput, BuildError> {
    build_with_toolchain(options, None)
}

pub(crate) fn build_with_toolchain(
    options: &BuildOptions,
    toolchain: Option<&str>,
) -> Result<BuildOutput, BuildError> {
    let working_dir = path::absolute(&options.working_dir)
        .context("failed to resolve the build's working directory")?;
    let metadata = fs::metadata(&working_dir).with_context(|| {
        format!(
            "failed to access the build directory {}",
            working_dir.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(anyhow::anyhow!(
            "build directory must be a directory: {}",
            working_dir.display()
        )
        .into());
    }
    let cargo_args = &options.cargo_args;
    let message_format = forwarded_json_message_format(cargo_args)?;
    let extra_flags = extra_rustflags(
        env_flag("CARGO_ENCODED_RUSTFLAGS")?.as_deref(),
        env_flag("RUSTFLAGS")?.as_deref(),
        env_flag(TARGET_RUSTFLAGS)?.as_deref(),
    );
    let selected;
    let toolchain = match toolchain {
        Some(toolchain) => toolchain,
        None => {
            selected = selected_nightly(&working_dir)?;
            &selected
        }
    };
    let linker_dir = check_build_tools(&working_dir, toolchain)?;
    let project_flags = builtins::project_rustflags(
        &working_dir,
        toolchain,
        cargo_args,
        options.arch,
        &extra_flags,
    )?;
    // The architecture and stack size can come from Cargo config files,
    // a forwarded `--config`, or rustflags environment variables.
    let target_rustflags: Vec<_> =
        project_flags.iter().chain(&extra_flags).cloned().collect();
    let (build_config, has_arch) = BuildConfig::load(
        options.arch,
        options.simd_0460,
        options.debug,
        &target_rustflags,
    )?;
    let unit_graph = builtins::unit_graph(
        &working_dir,
        toolchain,
        &build_config,
        cargo_args,
    )?;
    // The toolchain owns the compiler builtins: it builds and caches them
    // itself and passes the artifact to the linker. They are deliberately not
    // in the application's Cargo dependency graph.
    let compiler_builtins = builtins::ensure(
        &working_dir,
        toolchain,
        &build_config,
        &unit_graph,
        cargo_args,
        &project_flags,
    )?;
    let [pre_link_flag, pre_link_arg] =
        builtins::pre_link_args(&compiler_builtins);

    let stack_size = build_config.stack_size();
    let arch = build_config.arch.as_str();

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
        // sBPF legalizes vector IR into scalar code. Disable vectorization
        // in the linker as well as in rustc.
        "link-arg=--llvm-args=-vectorize-slp=false",
        "link-arg=--llvm-args=-vectorize-loops=false",
        format!("link-arg=--export={SOLANA_COMPILER_BUILTINS_SYMBOLS}"),
        format!("link-arg=--llvm-args=-bpf-stack-size={stack_size}"),
        "link-arg=--llvm-args=--bpf-max-stores-per-memfunc=5",
        "link-arg=--llvm-args=--disable-gotox",
        "link-arg=--llvm-args=--disable-ldsx",
        "link-arg=--llvm-args=--disable-movsx",
        "link-arg=--llvm-args=--disable-bswap",
        "link-arg=--llvm-args=--disable-gotol",
        // sBPF has no vector registers, but upstream LLVM's BPF cost model
        // lets the SLP vectorizer form <2 x i64> operations that codegen then
        // scalarizes with extra moves and spills. Disable it in rustc and in
        // the linker, whose LTO pipeline would otherwise vectorize again.
        "no-vectorize-slp",
        "link-arg=--llvm-args=-vectorize-slp=false",
        // LLVM's default SelectionDAG scheduler (ILP) hoists independent
        // loads ahead of their uses to overlap latency on superscalar CPUs.
        // sBPF charges per instruction and has only ten registers, so the
        // hoisted values are spilled and reloaded. Keep source order.
        "link-arg=--llvm-args=-pre-RA-sched=source";
        pre_link_flag.to_string_lossy(),
        pre_link_arg.to_string_lossy(),
        // Code is generated in the linker. This comes before the
        // `--cpu-features` rustc derives from `-C target-feature` and before
        // any `-C link-arg`, and sbpf-linker lets a later setting of a feature
        // override it, so the project can still opt out.
        "-Z",
        "pre-link-arg=--cpu-features=+allows-misaligned-mem-access",
    );
    rustflags.extend(RUSTC_NO_VECTORIZATION.map(str::to_owned));
    rustflags.extend(target_cfg_rustflags(build_config.arch));
    if !has_arch {
        rustflags.extend(["-C".into(), format!("link-arg=--arch={arch}")]);
    }
    if let Some(path) = &options.debug_dump {
        rustflags.extend(debug_dump_rustflags(&working_dir, path)?);
    }
    if options.debug {
        rustflags.extend(["-C".into(), "link-arg=--btf".into()]);
    }
    if let Some(path) = cargo_config2::Walk::new(&working_dir).next() {
        eprintln!("using Cargo config at {}", path.display());
    }

    let mut command = cargo_command(&working_dir, toolchain);
    let mut paths = vec![linker_dir];
    if let Some(path) = env::var_os("PATH") {
        paths.extend(env::split_paths(&path));
    }
    command.env("PATH", env::join_paths(paths).context("invalid build PATH")?);
    command.arg("build");
    let profile = forwarded_profile(cargo_args);
    if !options.debug && profile.is_none() {
        command.arg("--release");
    }
    command
        .arg("--target")
        .arg(BPFEL_TARGET)
        .arg("-Z")
        .arg("build-std=core,alloc")
        // Cargo merges these after any rustflags from Cargo config, and before
        // any `--config` passed through below.
        .arg("--config")
        .arg(format!(
            "target.{BPFEL_TARGET}.rustflags={}",
            rustflags.into_iter().collect::<Array>()
        ))
        .arg("--config")
        .arg(match &profile {
            Some(profile) => format!("profile.{profile}.lto=\"off\""),
            None => build_config.lto_config(),
        });
    command.args(cargo_args);
    for _ in 0..options.verbose {
        command.arg("--verbose");
    }
    // Cargo reports artifacts even when it reuses a previous build.
    if !message_format {
        command.arg("--message-format=json-render-diagnostics");
    }
    command.stdout(Stdio::piped());
    command.env_remove(TARGET_RUSTFLAGS);
    append_rustflags(&mut command, &extra_flags);

    if options.verbose > 0 {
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
    let mut child = command.spawn().context("failed to start Cargo build")?;
    let stdout =
        child.stdout.take().context("failed to pipe Cargo's stdout")?;
    let reported_programs = collect_programs(
        stdout,
        &working_dir,
        &unit_graph.requested_program_packages(),
        message_format,
    );
    let status = child.wait().context("failed to wait for Cargo build")?;
    if !status.success() {
        return Err(BuildError::CargoFailed(status));
    }

    // Cargo can report host and SBPF artifacts for the same package and target
    // when it is also a build dependency. Their ELF headers identify the
    // architecture even when Cargo uses a custom build directory.
    let is_sbpf_elf = |path: &Path| -> Result<bool> {
        const EM_BPF: u16 = 247;
        const EM_SBPF: u16 = 263;

        let mut header = [0; 64];
        fs::File::open(path)
            .and_then(|mut artifact| artifact.read_exact(&mut header))
            .with_context(|| {
                format!("failed to read the ELF header of {}", path.display())
            })?;
        let elf64_little_endian = header.starts_with(b"\x7fELF\x02\x01");
        let machine = u16::from_le_bytes([header[18], header[19]]);
        Ok(elf64_little_endian && matches!(machine, EM_BPF | EM_SBPF))
    };

    let mut programs = Vec::new();
    for program in reported_programs? {
        if is_sbpf_elf(&program.elf_path)? {
            programs.push(program);
        }
    }
    Ok(BuildOutput { programs })
}

/// Cargo can run the linker from the workspace root even when the build starts
/// in a member directory.
fn debug_dump_rustflags(
    working_dir: &Path,
    dir: &Path,
) -> Result<[String; 4]> {
    if dir.as_os_str().is_empty() {
        bail!("invalid --debug-dump directory: path is empty");
    }
    let dir = working_dir.join(dir);
    Ok([
        "-C".into(),
        format!("link-arg=--dump-module={}", dir.display()),
        "-C".into(),
        format!("link-arg=--dump-cfg-dir={}", dir.display()),
    ])
}

fn collect_programs(
    stdout: impl io::Read,
    working_dir: &Path,
    requested: &HashSet<&str>,
    echo: bool,
) -> Result<Vec<ProgramArtifact>> {
    let mut programs = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if echo {
            writeln!(io::stdout().lock(), "{line}")?;
        }
        let Ok(Message::CompilerArtifact(artifact)) =
            serde_json::from_str(&line)
        else {
            continue;
        };
        if !artifact.target.is_kind(TargetKind::CDyLib)
            || !requested.contains(artifact.package_id.repr.as_str())
        {
            continue;
        }
        for file in artifact.filenames {
            if file.extension() != Some("so") {
                continue;
            }
            let name =
                file.file_stem().context("program without a file name")?;
            programs.push(ProgramArtifact {
                name: name.strip_prefix("lib").unwrap_or(name).into(),
                manifest_path: working_dir
                    .join(artifact.manifest_path.as_std_path()),
                elf_path: working_dir.join(file.as_std_path()),
            });
        }
    }
    Ok(programs)
}

pub(crate) fn selected_nightly(working_dir: &Path) -> Result<String> {
    let selected =
        match env_flag("RUSTUP_TOOLCHAIN")?.filter(|name| !name.is_empty()) {
            Some(name) => Some(name),
            None => active_toolchain(working_dir)?,
        };
    Ok(selected
        .filter(|toolchain| {
            is_dated_nightly(toolchain)
                || setup::compiler_version(working_dir, toolchain, false)
                    .is_ok_and(|compiler| {
                        matches!(
                            compiler.channel,
                            Channel::Nightly | Channel::Dev
                        )
                    })
        })
        .unwrap_or_else(|| "nightly".into()))
}

fn active_toolchain(working_dir: &Path) -> Result<Option<String>> {
    let output = Command::new("rustup")
        .current_dir(working_dir)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["show", "active-toolchain"])
        .output();
    let output = match output {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        output => {
            output.context("failed to query rustup's active toolchain")?
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        for line in stderr.lines() {
            if line == "error: no active toolchain" {
                return Ok(None);
            }
            if let Some(name) = line
                .strip_prefix("error: toolchain '")
                .and_then(|line| line.strip_suffix("' is not installed"))
            {
                // A missing dated nightly can be installed by the build.
                return Ok(Some(name.into()));
            }
        }
        bail!(
            "failed to query rustup's active toolchain: {}",
            stderr.trim_end()
        );
    }

    let stdout = std::str::from_utf8(&output.stdout)
        .context("rustup's active toolchain output was not valid UTF-8")?;
    Ok(stdout.lines().next().filter(|line| !line.is_empty()).map(|line| {
        // The reason follows the name, which can be a path containing spaces.
        line.strip_suffix(" (default)")
            .or_else(|| {
                [" (overridden by ", " (directory override for "]
                    .into_iter()
                    .find_map(|reason| {
                        line.split_once(reason).map(|(name, _)| name)
                    })
            })
            .unwrap_or(line)
            .to_owned()
    }))
}

fn is_dated_nightly(toolchain: &str) -> bool {
    toolchain
        .strip_prefix("nightly-")
        .and_then(|rest| rest.split_at_checked(10))
        .is_some_and(|(date, host)| {
            (host.is_empty() || host.starts_with('-'))
                && date.bytes().enumerate().all(|(i, byte)| match i {
                    4 | 7 => byte == b'-',
                    _ => byte.is_ascii_digit(),
                })
        })
}

fn check_build_tools(
    working_dir: &Path,
    toolchain: &str,
) -> Result<PathBuf, BuildError> {
    if toolchain == "nightly" {
        return setup::check(working_dir)
            .map_err(BuildError::ToolchainUnavailable);
    }
    let install = is_dated_nightly(toolchain)
        && env::var_os("RUSTUP_AUTO_INSTALL").is_none_or(|value| value != "0");
    let metadata = setup::compiler_version(working_dir, toolchain, install)
        .with_context(|| {
            format!("failed to read the Rust version for {toolchain}")
        })?;
    if let Err(error) = setup::check_compiler(&metadata) {
        if toolchain.strip_prefix("nightly-") == Some(metadata.host.as_str()) {
            return Err(BuildError::ToolchainUnavailable(error));
        }
        return Err(anyhow::anyhow!("Toolchain {toolchain}. {error}").into());
    }
    let linker = setup::check_linker(working_dir)
        .map_err(BuildError::ToolchainUnavailable)?;
    if install {
        let sysroot = Command::new("rustup")
            .current_dir(working_dir)
            .args(["run", toolchain, "rustc", "--print", "sysroot"])
            .output()
            .context("failed to locate the pinned toolchain's sysroot")?;
        if !sysroot.status.success() {
            return Err(anyhow::anyhow!(
                "failed to locate the pinned toolchain's sysroot: {}",
                String::from_utf8_lossy(&sysroot.stderr).trim_end()
            )
            .into());
        }
        let sysroot = std::str::from_utf8(&sysroot.stdout)
            .context("the pinned toolchain's sysroot was not valid UTF-8")?;
        if !Path::new(sysroot.trim_end_matches(['\r', '\n']))
            .join("lib/rustlib/src/rust/library/Cargo.toml")
            .is_file()
        {
            setup::run(Command::new("rustup").current_dir(working_dir).args(
                ["component", "add", "rust-src", "--toolchain", toolchain],
            ))?;
        }
    }
    Ok(linker)
}

fn cargo_command(working_dir: &Path, toolchain: &str) -> Command {
    let mut command = Command::new("cargo");
    // Global rustflags would bypass the target-specific flags of these builds.
    command
        .current_dir(working_dir)
        .arg(format!("+{toolchain}"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS");
    command
}

fn metadata_command(working_dir: &Path, toolchain: &str) -> MetadataCommand {
    let mut command = MetadataCommand::new();
    command
        .cargo_path("cargo")
        .current_dir(working_dir)
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS");
    command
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
            .arg(format!("target.{BPFEL_TARGET}.rustflags={flags}"));
    }
}

/// Compiler options that affect Cargo's evaluation of target cfg predicates.
fn target_cfg_rustflags(arch: SbpfArch) -> Vec<String> {
    let cpu = match arch {
        SbpfArch::V0 => "v2",
        SbpfArch::V3 => "v4",
    };
    [
        "-C",
        "panic=abort",
        "-C",
        "relocation-model=static",
        "-C",
        &format!("target-cpu={cpu}"),
        "--cfg=target_os=\"solana\"",
        "--cfg=target_feature=\"static-syscalls\"",
        "-A",
        "explicit_builtin_cfgs_in_flags",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_dump_directory_is_relative_to_the_build_directory() {
        let working_dir = env::current_dir().unwrap().join("program");
        let expected = working_dir.join("dumps");
        let flags =
            debug_dump_rustflags(&working_dir, Path::new("dumps")).unwrap();
        assert_eq!(
            flags[1],
            format!("link-arg=--dump-module={}", expected.display())
        );
        assert_eq!(
            flags[3],
            format!("link-arg=--dump-cfg-dir={}", expected.display())
        );
        assert_eq!(
            debug_dump_rustflags(&working_dir, &expected).unwrap(),
            flags
        );
    }

    #[test]
    fn programs_built_as_dependencies_are_left_out() {
        let artifact = |name: &str| {
            format!(
                r#"{{"reason": "compiler-artifact",
                    "package_id": "path+file:///ws/programs/{name}#0.1.0",
                    "manifest_path": "/ws/programs/{name}/Cargo.toml",
                    "target": {{"kind": ["cdylib", "lib"],
                               "crate_types": ["cdylib", "lib"],
                               "name": "{name}",
                               "src_path": "/ws/programs/{name}/src/lib.rs",
                               "edition": "2021", "doc": true,
                               "doctest": true, "test": true}},
                    "profile": {{"opt_level": "3", "debuginfo": 0,
                                "debug_assertions": false,
                                "overflow_checks": false, "test": false}},
                    "features": [],
                    "filenames": ["/ws/target/bpfel-unknown-none/release/{name}.so",
                                  "/ws/target/bpfel-unknown-none/release/lib{name}.rlib"],
                    "executable": null, "fresh": false}}"#
            )
            .replace('\n', " ")
        };
        // Building alpha also builds beta, its no-entrypoint dependency.
        let stdout = format!("{}\n{}\n", artifact("beta"), artifact("alpha"));
        let programs = collect_programs(
            stdout.as_bytes(),
            Path::new("/ws"),
            &HashSet::from(["path+file:///ws/programs/alpha#0.1.0"]),
            false,
        )
        .unwrap();
        let names: Vec<_> =
            programs.iter().map(|program| program.name.as_str()).collect();
        assert_eq!(names, ["alpha"]);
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
