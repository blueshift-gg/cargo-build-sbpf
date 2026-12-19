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
    cargo {build-sbpf | test-sbpf} [OPTIONS] [-- <CARGO_ARGS>...]

ARGUMENTS:
    [CARGO_ARGS]...    Arguments passed directly to `cargo +nightly build`

OPTIONS:
        --dump               Write an ELF report and disassembly beside each program
        --debug-dump <DIR>   Dump the LLVM `.ll` and CFG `.dot` files into the directory
        --debug              Build in debug mode
    -h, --help               Print help
    -v, --verbose            Show the Cargo command and enable Cargo's verbose output
    -V, --version            Print version
```

Both commands accept the same options and use the same SBPF build
configuration. Builds require sBPF v3. Selecting v0 returns an error.
`cargo test-sbpf` runs `cargo test` after a successful SBPF
build, using the selected packages and features and Cargo's default test profile.

Programs go to `deploy` in Cargo's target directory (`target/deploy` by
default). `cargo test-sbpf` sets `SBF_OUT_DIR` to that directory so host
tests can load the compiled programs. It also enables any `test-sbf` and
`test-bpf` features declared by the packages under test.

`--dump` writes `<program>-dump.txt` in the deploy directory. It uses
nightly's `llvm-tools` component, which you can install with
`rustup component add llvm-tools --toolchain nightly`.

## Setup

Minimum requirements for building a Solana program

- nightly Rust 1.100 or newer with `rust-src`
- `sbpf-linker` ^0.3.0

The build fetches and caches `solana-compiler-builtins` ^0.4 automatically.

After installing or upgrading, run `cargo build-sbpf setup`. It installs or updates these dependencies.

- Nightly Rust and its `rust-src` component, using `rustup`
- The latest `cargo-binstall` if it is missing, using stable Cargo
- The newest matching `sbpf-linker`, using `cargo binstall`
