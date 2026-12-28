# cargo-build-sbpf

Build a Solana program with upstream nightly Rust.

## Installation

```sh
cargo install cargo-build-sbpf
```

Install or update the nightly toolchain, `rust-src`, and sbpf-linker

```sh
cargo build-sbpf setup
```

## CLI syntax

```text
USAGE:
    cargo build-sbpf [OPTIONS] [-- <CARGO_ARGS>...]
    cargo test-sbpf  [OPTIONS] [CARGO_TEST_ARGS]... [-- <TEST_ARGS>...]

ARGUMENTS:
    [CARGO_ARGS]...         Arguments passed directly to the nightly Cargo build (`build-sbpf`)
    [CARGO_TEST_ARGS]...    Arguments forwarded to `cargo test` (`test-sbpf`)
    [TEST_ARGS]...          Arguments forwarded to the test binary (`test-sbpf`)

OPTIONS:
        --dump               Write an ELF report and disassembly beside each program
        --debug-dump <DIR>   Dump the LLVM `.ll` and CFG `.dot` files into the directory
        --debug              Build in debug mode
        --build-arg <ARG>    Extra argument forwarded only to `cargo build` (`test-sbpf`)
    -h, --help               Print help
    -v, --verbose            Show the Cargo command and enable Cargo's verbose output
    -V, --version            Print version
```

Both commands accept the same options and use the same SBPF build
configuration. Builds require sBPF v3. Selecting v0 returns an error.
`cargo test-sbpf` builds the sBPF program with the shared Cargo options
(package, feature, manifest, and workspace flags) and forwards
`[CARGO_TEST_ARGS]...` and `[-- <TEST_ARGS>...]` directly to `cargo test`.

Programs go to `deploy` in Cargo's target directory (`target/deploy` by
default). `cargo test-sbpf` sets `SBF_OUT_DIR` to that directory so host
tests can load the compiled programs. It also enables any `test-sbf` and
`test-bpf` features declared by the packages under test.

`--dump` writes `<program>-dump.txt` in the deploy directory. It uses
nightly's `llvm-tools` component, which you can install with
`rustup component add llvm-tools --toolchain <toolchain>`.

## Setup

Minimum requirements for building a Solana program

- nightly Rust 1.100 or newer with LLVM 23 or newer and `rust-src`
- `sbpf-linker` ^0.3.0

The build fetches and caches `solana-compiler-builtins` ^0.4 automatically.

Use `cargo +nightly-2026-12-18 build-sbpf` or pin the date with
`channel = "nightly-2026-12-18"` in the `[toolchain]` section of
`rust-toolchain.toml`. A compatible dated nightly gets its matching
`rust-src` if needed. Stable and beta selections fall back to rolling nightly.
Library builds use Rustup's selection for `BuildOptions::working_dir`,
with an inherited `RUSTUP_TOOLCHAIN` taking precedence.

After installing or upgrading, run `cargo build-sbpf setup`. It installs or updates these dependencies.

- Nightly Rust and its `rust-src` component, using `rustup`
- The latest `cargo-binstall` if it is missing, using stable Cargo
- The newest matching `sbpf-linker`, using `cargo binstall`
