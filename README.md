# berth

berth is a virtualization platform written in Rust, inspired by Proxmox. It is
at an early stage: only the repository foundation and a placeholder CLI exist
so far.

## Planned platforms

- A bare-metal appliance OS for x86_64 and Raspberry Pi 4/5.
- A systemd daemon on any Linux distribution, using KVM with Cloud Hypervisor
  and QEMU backends.
- A launchd daemon on Apple Silicon macOS, using Virtualization.framework.
  Intel Macs are not a target.

berth will be managed through a web UI, an HTTP API, a CLI and Nix.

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

| Recipe       | Action                                               |
| ------------ | ---------------------------------------------------- |
| `just`       | List recipes                                         |
| `just check` | Run all checks (`nix flake check`)                   |
| `just test`  | Run tests (`cargo nextest run --workspace`)          |
| `just lint`  | Run clippy, denying warnings                         |
| `just fmt`   | Format the tree (`nix fmt`)                          |
| `just watch` | Run [bacon](https://dystroy.org/bacon/) continuously |

## Repository layout

```
crates/             workspace members; crates/berth is the CLI
nix/                flake-parts modules imported by flake.nix
  rust.nix          toolchain, package and Rust checks
  devshell.nix      dev shell and pre-commit hook
  formatting.nix    treefmt formatter and check
flake.nix           flake entry point
rust-toolchain.toml pinned Rust toolchain, the single source of truth
Cargo.toml          virtual workspace, shared metadata and lints
```

Tool configuration lives at the root: `rustfmt.toml`, `clippy.toml`,
`deny.toml` (cargo-deny), `bacon.toml`, `justfile`, `.editorconfig` and
`.envrc` (direnv).
