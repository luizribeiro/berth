# berth

Rust workspace for a Proxmox-inspired virtualization platform. See README.md
for the overview and layout.

## Commands

Run inside the dev shell (`direnv allow` or `nix develop`).

- Build: `cargo build --workspace`
- Test: `just test` (`cargo nextest run --workspace`)
- Lint: `just lint` (clippy, `--deny warnings`)
- Format: `just fmt` (`nix fmt`, runs treefmt: rustfmt, taplo, nixfmt, deadnix, statix)
- Full gate: `just check` (`nix flake check`)

Before each commit, run `just lint` and `just test`; the pre-commit hook runs
treefmt on the staged files. Run `just check` before handing off a batch of
commits: it builds the package and every flake check, which is too slow for
each commit. Warnings fail both `just lint` and `just check`.

`checks.audit` reads advisories from the locked `advisory-db` flake input, so
new advisories only show up after `nix flake update advisory-db`.

## Workspace conventions

- New crates go under `crates/` and inherit workspace metadata
  (`version.workspace = true`, etc.) and lints (`[lints] workspace = true`).
- `rust-toolchain.toml` is the single source of truth for the toolchain; the
  flake reads it. `rust-version` in `Cargo.toml` must equal its channel
  (`checks.rust-version` enforces this); do not pin the toolchain anywhere else.
- `unsafe_code` is denied workspace-wide. Any exception needs a `// SAFETY:`
  comment and an `#[allow(unsafe_code)]` on the narrowest item possible.
- `unwrap_used`, `dbg_macro`, `todo` and `unimplemented` are clippy warnings;
  `unwrap` is allowed in tests via `clippy.toml`.
- Do not put linker settings in `.cargo/config.toml`; faster dev linking
  (clang + mold) is set by environment variables in the dev shell only.
