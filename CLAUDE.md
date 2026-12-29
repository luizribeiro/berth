# roost

Rust workspace for a Proxmox-inspired virtualization platform. See README.md
for the overview and layout.

## Commands

Run inside the dev shell (`direnv allow` or `nix develop`).

- Build: `cargo build --workspace`
- Test: `just test` (`cargo nextest run --workspace`)
- Lint: `just lint` (clippy, `--deny warnings`)
- Format: `just fmt` (`nix fmt`, runs treefmt: rustfmt, taplo, nixfmt, deadnix, statix)
- Dependency rules: `just deps`; WebAssembly build of the portable crates: `just wasm`
- Generated files: `just schema`, and `just bless` for goldens. Never edit
  `openapi.json`, `commands.json`, `backends.json`, `feature-index.json` or
  `docs/feature-index.md` or `docs/permissions.md` by hand
- Find a behavior in the [feature index](docs/feature-index.md), then run
  `just features --feature vm.move` to see exact test selectors.
  `just features --json` includes command and API links, claims by target
  and any loaded results. For joins, see the [SQLite example](docs/testing.md#running-tests-and-saving-evidence).
- Slow tests: `just conformance <backend>`, `just e2e <file>`, `just vm <name>`;
  `just e2e-gc` removes what killed runs left behind
- Full gate: `just check` (`nix flake check` and `just wasm`)

Before each commit, run `just lint` and `just test`; the pre-commit hook runs
treefmt on the staged files. Run `just check` before handing off a batch of
commits: it builds the package and every flake check, which is too slow for
each commit. Warnings fail both `just lint` and `just check`.

`checks.audit` reads advisories from the locked `advisory-db` flake input, so
new advisories only show up after `nix flake update advisory-db`.

## Workspace conventions

- New crates go under [the appropriate group](crates/README.md) and inherit workspace metadata
  (`version.workspace = true`, etc.) and lints (`[lints] workspace = true`).
  They also need a layer in `xtask/layers.toml`; crates in the `portable` layer
  must build for `wasm32-unknown-unknown`, so they take the clock and
  randomness as parameters.
- To add or change an option, right, operation, collection, command or backend,
  follow [docs/features.md](docs/features.md). It also lists what no error asks
  for.
- An ignored test says in its reason what it shows, as
  `#[ignore = "e2e; shows vm.move on any"]`. Any other test can say so in its
  documentation.
- A commit retiring a feature, input or last behavioral claim records that
  with `Retires-Feature:`, `Retires-Input:` or `Retires-Coverage:`.
  See [testing](docs/testing.md#retiring-a-feature-or-an-input).
- Missing features return `Problem::not_implemented`, never an empty or
  successful answer.
- Files in `nix/`, `nix/checks/` and `nix/tests/` are found by name; do not
  register them in `flake.nix`.
- `rust-toolchain.toml` is the single source of truth for the toolchain; the
  flake reads it. `rust-version` in `Cargo.toml` must equal its channel
  (`checks.rust-version` enforces this); do not pin the toolchain anywhere else.
- `unsafe_code` is denied workspace-wide. Any exception needs a `// SAFETY:`
  comment and an `#[allow(unsafe_code)]` on the narrowest item possible.
- `unwrap_used`, `dbg_macro`, `todo` and `unimplemented` are clippy warnings;
  `unwrap` is allowed in tests via `clippy.toml`.
- Do not put linker settings in `.cargo/config.toml`; faster dev linking
  (clang + mold) is set by environment variables in the dev shell only.
