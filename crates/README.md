# Where a crate belongs

Choose the first row that describes the package's primary job. Keep the Cargo package name, including any `roost-` prefix. Use the short name for the directory.

| Directory | When to use it | Examples |
| --- | --- | --- |
| `tests/` | Runs a suite across crates or provides its harness | `checks`, `conformance`, `e2e` |
| `bin/` | Ships an executable, including a package that also exports a library | `roost`, `roostd`, `archive`, `relay` |
| `backends/` | Implements a specific virtual machine monitor or simulator | `qemu`, `vz`, `fake` |
| `daemon/` | Defines or implements an internal service wired into `roostd` | `service`, `storage`, `backup` |
| `portable/` | Provides logic or contracts that must build for `wasm32-unknown-unknown` | `types`, `api`, `backup-core` |
| `platform/` | Provides or consumes runtime infrastructure | `store`, `host`, `client`, `transport` |

For example, the `storage` service uses the `store` library to persist data. The `relay` runs as a separate process. Tests specific to one crate stay with that crate.

Register the package in [the dependency rules](../xtask/layers.toml) and run `just deps`. Those layers govern dependencies independently of the directory names. For example, `daemon/service` belongs to the platform dependency layer so all the daemon services can use its interfaces. The workspace tooling lives in [xtask](../xtask).

[How Roost features get built](../docs/features.md) follows an operation through these packages, and says what to change in each.
