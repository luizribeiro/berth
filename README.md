# berth

berth is a virtualization platform written in Rust, inspired by Proxmox. It is
at an early stage: the crates and their interfaces exist, most of the code
behind them does not, and nothing runs a VM yet.

## Planned platforms

- A bare-metal appliance OS for x86_64 and Raspberry Pi 4/5.
- A systemd daemon on any Linux distribution, using KVM with Cloud Hypervisor
  and QEMU backends.
- A launchd daemon on Apple Silicon macOS, using Virtualization.framework.
  Intel Macs are not a target.

berth will be managed through a web UI, an HTTP API, a CLI and Nix.

## Packages

The flake builds the programs in two ways:

- `berth-dist` (the CLI) and `berth-node-dist` (everything a node runs) are the
  ones to install.
- `berth` and `berth-node` are for tests. They build faster, but still contain
  the addresses of public relays that berth never uses.

## Development quickstart

The development environment is provided by a Nix flake. With
[direnv](https://direnv.net/):

```sh
direnv allow
```

Or without it:

```sh
nix develop
```

Common tasks are available through [just](https://github.com/casey/just):

| Recipe                    | Action                                               |
| ------------------------- | ---------------------------------------------------- |
| `just`                    | List recipes                                         |
| `just check`              | Run all checks (`nix flake check` and `just wasm`)   |
| `just dist-check`         | Build the packages to install and check them (slow)  |
| `just test`               | Run tests (`cargo nextest run --workspace`)          |
| `just lint`               | Run clippy, denying warnings                         |
| `just fmt`                | Format the tree (`nix fmt`)                          |
| `just watch`              | Run [bacon](https://dystroy.org/bacon/) continuously |
| `just schema`             | Regenerate the files that come from the API's types  |
| `just conformance <name>` | Run the VMM cases against `fake`, `qemu` or `ch`     |
| `just e2e <file>`         | Run one file of end-to-end tests (needs KVM)         |
| `just vm <name>`          | Run one NixOS VM test (needs KVM)                    |

GitHub Actions runs the same recipes for every push to `main` or `ci/**` and
every pull request (`.github/workflows/ci.yml`). It finds end-to-end tests,
conformance cases and VM tests by itself; a job with nothing to run is skipped.

## Repository layout

```
crates/             workspace members
  berth             the CLI
  berthd            the daemon; berth-privd is its privileged helper
  berth-api         every operation and resource of the API
xtask/              dependency rules and generated files
  layers.toml       the layer of every crate
nix/                flake-parts modules; flake.nix imports every file
  module/, guest/   NixOS modules for nodes and guests
  checks/, tests/   flake checks and VM tests, found by file name
docs/adr/           architecture decisions
flake.nix           flake entry point
rust-toolchain.toml pinned Rust toolchain, the single source of truth
Cargo.toml          virtual workspace, shared metadata and lints
```

Tool configuration lives at the root: `rustfmt.toml`, `clippy.toml`,
`deny.toml` (cargo-deny), `bacon.toml`, `justfile`, `.editorconfig` and
`.envrc` (direnv).

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or
the [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
