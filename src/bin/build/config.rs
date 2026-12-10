use std::{env, ffi::OsString, fs, path::PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use cargo_build_sbpf::SbpfArch;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BuildConfig {
    pub(crate) arch: SbpfArch,
    pub(crate) simd_0460: bool,
    pub(crate) debug: bool,
}

pub(crate) struct CargoConfig {
    pub(crate) path: PathBuf,
    pub(crate) has_arch: bool,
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
    pub(crate) fn load(
        cli_arch: Option<SbpfArch>,
        simd_0460: bool,
        debug: bool,
    ) -> Result<(Self, Option<CargoConfig>)> {
        let current_dir = env::current_dir()?;
        let Some(path) = cargo_config2::Walk::new(&current_dir).next() else {
            return Ok((
                Self { arch: cli_arch.unwrap_or_default(), simd_0460, debug },
                None,
            ));
        };

        let config = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cargo_config: cargo_config2::de::Config =
            toml_edit::de::from_str(&config).with_context(|| {
                format!("invalid Cargo config in {}", path.display())
            })?;
        let rustflags = cargo_config
            .target
            .get("bpfel-unknown-none")
            .and_then(|target| target.rustflags.as_ref())
            .map(|flags| {
                flags
                    .flags
                    .iter()
                    .map(|flag| flag.val.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut configured_arch = None;
        let mut configured_stack_size = None;
        for flag in &rustflags {
            let flag = flag.strip_prefix("-C").unwrap_or(flag).trim_start();

            if let Some(value) = flag.strip_prefix("link-arg=--arch=") {
                let arch = match value {
                    "v0" => SbpfArch::V0,
                    "v3" => SbpfArch::V3,
                    _ => bail!(
                        "unsupported SBPF architecture `{value}` in {}",
                        path.display()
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
                    format!(
                        "invalid BPF stack size `{value}` in {}",
                        path.display()
                    )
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
                "warning: Cargo config at {} sets BPF stack size {configured}, but this build requires {expected}; overriding it. Update or remove the value to silence this warning.",
                path.display()
            );
        }

        Ok((
            build_config,
            Some(CargoConfig { path, has_arch: configured_arch.is_some() }),
        ))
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
    fn loads_string_rustflags_and_rejects_conflicts() {
        let root = env::temp_dir().join(format!(
            "cargo-build-sbpf-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let project = root.join("project");
        fs::create_dir_all(project.join(".cargo")).unwrap();
        fs::write(
            project.join(".cargo/config.toml"),
            r#"[target.bpfel-unknown-none]
rustflags = "-C link-arg=--arch=v0 -C link-arg=--llvm-args=-bpf-stack-size=8192"
"#,
        )
        .unwrap();

        let original_dir = env::current_dir().unwrap();
        env::set_current_dir(&project).unwrap();
        let loaded = BuildConfig::load(None, false, false);
        let conflict = BuildConfig::load(Some(SbpfArch::V3), false, false);
        fs::write(
            project.join(".cargo/config.toml"),
            r#"[target.bpfel-unknown-none]
rustflags = "-C link-arg=--llvm-args=-bpf-stack-size=8192"
"#,
        )
        .unwrap();
        let cli_only = BuildConfig::load(Some(SbpfArch::V0), false, false);
        // Without a stack size there is nothing to do: the build supplies it.
        fs::write(project.join(".cargo/config.toml"), "[net]\nretry = 3\n")
            .unwrap();
        let unrelated = BuildConfig::load(None, false, false);
        // A different one is overridden, and the config is left alone.
        let mismatched_config = r#"[target.bpfel-unknown-none]
rustflags = ["-C", "link-arg=--llvm-args=-bpf-stack-size=8192"]
"#;
        fs::write(project.join(".cargo/config.toml"), mismatched_config)
            .unwrap();
        let mismatched = BuildConfig::load(Some(SbpfArch::V3), false, false);
        let after =
            fs::read_to_string(project.join(".cargo/config.toml")).unwrap();
        env::set_current_dir(original_dir).unwrap();
        fs::remove_dir_all(root).unwrap();

        let (loaded, cargo_config) = loaded.unwrap();
        assert_eq!(loaded.arch, SbpfArch::V0);
        assert!(cargo_config.unwrap().has_arch);
        assert!(conflict
            .err()
            .unwrap()
            .to_string()
            .contains("architecture conflict"));
        let (cli_only, cargo_config) = cli_only.unwrap();
        assert_eq!(cli_only.arch, SbpfArch::V0);
        assert!(!cargo_config.unwrap().has_arch);
        assert!(!unrelated.unwrap().1.unwrap().has_arch);
        assert_eq!(mismatched.unwrap().0.stack_size(), 4096);
        assert_eq!(after, mismatched_config);
    }
}
