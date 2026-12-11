use std::ffi::OsString;

use anyhow::{anyhow, bail, Context, Result};
use cargo_build_sbpf::SbpfArch;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BuildConfig {
    pub(crate) arch: SbpfArch,
    pub(crate) simd_0460: bool,
    pub(crate) debug: bool,
}

fn check_conflict<T: Copy + Eq>(
    configured: &mut Option<T>,
    value: T,
) -> std::result::Result<(), (T, T)> {
    match *configured {
        Some(previous) if previous != value => Err((previous, value)),
        None => {
            *configured = Some(value);
            Ok(())
        }
        _ => Ok(()),
    }
}

impl BuildConfig {
    /// Reads the SBPF architecture and stack size from the target rustflags
    /// the program's build gets: every Cargo config file, the
    /// `CARGO_TARGET_BPFEL_UNKNOWN_NONE_RUSTFLAGS` and forwarded `--config`,
    /// then `RUSTFLAGS`. Also reports whether they set the architecture, in
    /// which case the build must not pass a second `--arch` to the linker.
    pub(crate) fn load(
        cli_arch: Option<SbpfArch>,
        simd_0460: bool,
        debug: bool,
        rustflags: &[String],
    ) -> Result<(Self, bool)> {
        let mut configured_arch = None;
        let mut configured_stack_size = None;
        for flag in rustflags {
            let flag = flag.strip_prefix("-C").unwrap_or(flag).trim_start();

            if let Some(value) = flag.strip_prefix("link-arg=--arch=") {
                let arch = match value {
                    "v0" => SbpfArch::V0,
                    "v3" => SbpfArch::V3,
                    _ => bail!(
                        "unsupported SBPF architecture `{value}` in the target rustflags"
                    ),
                };
                check_conflict(&mut configured_arch, arch).map_err(|_| {
                    anyhow!(
                        "Cargo config contains conflicting SBPF architectures"
                    )
                })?;
            }

            let stack_size = flag
                .strip_prefix("link-arg=--llvm-args=-bpf-stack-size=")
                .or_else(|| {
                    flag.strip_prefix("link-arg=--llvm-args=--bpf-stack-size=")
                });
            if let Some(value) = stack_size {
                let value = value.parse::<u64>().with_context(|| {
                    format!("invalid BPF stack size `{value}` in the target rustflags")
                })?;
                check_conflict(&mut configured_stack_size, value).map_err(
                    |_| anyhow!("Cargo config contains conflicting BPF stack sizes"),
                )?;
            }
        }

        let mut arch = cli_arch;
        if let Some(configured) = configured_arch {
            check_conflict(&mut arch, configured).map_err(
                |(requested, configured)| {
                    anyhow!(
                        "SBPF architecture conflict: --arch {} was requested, but Cargo config specifies {}",
                        requested.as_str(),
                        configured.as_str()
                    )
                },
            )?;
        }
        let arch = arch.unwrap_or_default();
        let build_config = Self { arch, simd_0460, debug };

        // The SBPF rustflags, stack size included, come after the config's,
        // so a different value here is overridden rather than used.
        let expected = build_config.stack_size();
        if let Some(configured) =
            configured_stack_size.filter(|&size| size != expected)
        {
            eprintln!(
                "warning: the target rustflags set BPF stack size {configured}, but this build requires {expected}; overriding it. Update or remove the value to silence this warning."
            );
        }

        Ok((build_config, configured_arch.is_some()))
    }

    pub(crate) fn stack_size(self) -> u64 {
        if self.arch == SbpfArch::V0 && !self.simd_0460 {
            8192
        } else {
            4096
        }
    }

    pub(crate) fn lto_config(self) -> String {
        let profile = if self.debug { "dev" } else { "release" };
        format!("profile.{profile}.lto=\"off\"")
    }
}

/// The profile a `--release`, `-r` or `--profile` forwarded to `cargo build`
/// selects. With one of those, the build doesn't add `--release` itself, since
/// Cargo rejects it twice or next to `--profile`.
pub(crate) fn forwarded_profile(cargo_args: &[OsString]) -> Option<String> {
    let mut profile = None;
    let mut args = cargo_args.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        match arg {
            "--" => break,
            "--release" | "-r" => profile = Some("release".to_string()),
            "--profile" => profile = args.next().map(str::to_string),
            _ => {
                if let Some(name) = arg.strip_prefix("--profile=") {
                    profile = Some(name.to_string());
                }
            }
        }
    }
    profile
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_size_policy() {
        assert_eq!(
            BuildConfig { arch: SbpfArch::V0, simd_0460: false, debug: false }
                .stack_size(),
            8192
        );
        for build in [
            BuildConfig { arch: SbpfArch::V0, simd_0460: true, debug: false },
            BuildConfig { arch: SbpfArch::V3, simd_0460: false, debug: false },
            BuildConfig { arch: SbpfArch::V3, simd_0460: true, debug: false },
        ] {
            assert_eq!(build.stack_size(), 4096);
        }
    }

    #[test]
    fn test_lto_config() {
        for build in [
            BuildConfig { arch: SbpfArch::V0, simd_0460: false, debug: false },
            BuildConfig { arch: SbpfArch::V3, simd_0460: true, debug: false },
        ] {
            assert_eq!(build.lto_config(), "profile.release.lto=\"off\"");
        }
        for build in [
            BuildConfig { arch: SbpfArch::V0, simd_0460: false, debug: true },
            BuildConfig { arch: SbpfArch::V3, simd_0460: true, debug: true },
        ] {
            assert_eq!(build.lto_config(), "profile.dev.lto=\"off\"");
        }
    }

    #[test]
    fn reads_the_forwarded_profile() {
        let profile = |args: &[&str]| {
            forwarded_profile(
                &args.iter().map(OsString::from).collect::<Vec<_>>(),
            )
        };
        assert_eq!(profile(&["-p", "program"]), None);
        assert_eq!(profile(&["--release"]).as_deref(), Some("release"));
        assert_eq!(profile(&["-r"]).as_deref(), Some("release"));
        assert_eq!(
            profile(&["--profile", "release-small"]).as_deref(),
            Some("release-small")
        );
        assert_eq!(profile(&["--profile=dev"]).as_deref(), Some("dev"));
    }

    #[test]
    fn reads_the_target_rustflags_of_every_config() {
        use std::{env, ffi::OsStr, fs};

        use crate::build::builtins::project_rustflags;

        let root = env::temp_dir().join(format!(
            "cargo-build-sbpf-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let project = root.join("project");
        let member = project.join("member");
        fs::create_dir_all(project.join(".cargo")).unwrap();
        fs::create_dir_all(member.join(".cargo")).unwrap();
        fs::write(
            project.join(".cargo/config.toml"),
            r#"[target.bpfel-unknown-none]
rustflags = "-C link-arg=--arch=v0 -C link-arg=--llvm-args=-bpf-stack-size=8192"
"#,
        )
        .unwrap();
        // A closer config that doesn't mention the target.
        fs::write(
            member.join(".cargo/config.toml"),
            "[net]
retry = 3
",
        )
        .unwrap();

        let load = |cli_arch| {
            let flags = project_rustflags(OsStr::new("cargo"), &[])?;
            BuildConfig::load(cli_arch, false, false, &flags)
        };
        let original_dir = env::current_dir().unwrap();
        env::set_current_dir(&project).unwrap();
        let loaded = load(None);
        let conflict = load(Some(SbpfArch::V3));
        env::set_current_dir(&member).unwrap();
        let from_member = load(None);
        env::set_current_dir(original_dir).unwrap();
        fs::remove_dir_all(root).unwrap();

        let (loaded, has_arch) = loaded.unwrap();
        assert_eq!(loaded.arch, SbpfArch::V0);
        assert!(has_arch);
        assert!(conflict
            .err()
            .unwrap()
            .to_string()
            .contains("architecture conflict"));
        let (from_member, has_arch) = from_member.unwrap();
        assert_eq!(from_member.arch, SbpfArch::V0);
        assert!(has_arch);
        assert_eq!(from_member.stack_size(), 8192);
    }

    #[test]
    fn overrides_a_mismatched_stack_size() {
        let flags = ["-C", "link-arg=--llvm-args=-bpf-stack-size=8192"]
            .map(str::to_string);
        let (cli_only, has_arch) =
            BuildConfig::load(Some(SbpfArch::V0), false, false, &flags)
                .unwrap();
        assert_eq!(cli_only.arch, SbpfArch::V0);
        assert!(!has_arch);
        let (mismatched, has_arch) =
            BuildConfig::load(Some(SbpfArch::V3), false, false, &flags)
                .unwrap();
        assert_eq!(mismatched.stack_size(), 4096);
        assert!(!has_arch);
        assert!(!BuildConfig::load(None, false, false, &[]).unwrap().1);
    }
}
