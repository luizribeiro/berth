# Finding and testing Roost features

Browse the [feature index](feature-index.md) for commands, API operations and test files. See [how Roost features get built](features.md) for where commands, API operations and capabilities get their catalogue keys.

Start in the development shell at the repository root. Listing the catalogue needs neither a hypervisor nor a guest image.

```sh
just features
just features --feature vm.snapshot
just features --backend hvf --missing-tests
just features --target kvm-arm64 --feature lifecycle.pause
just features --feature vm.move --env virtual
just features --json | jq '.targets[] | [.id, .backend, .accelerator, .arch]'
```

A feature is a behavior someone can ask Roost to provide. A backend capability is the subset that placement can require of a VMM. A pool advertises storage operations separately. For example, `vm.snapshot.restore` is a command and an API call. Its tests also exercise `storage.snapshot`. Neither needs a new flag in the VMM protocol.

## Reading the results

- **Offers** describe the reference configurations in the [backend guide](guide/backend-support.md). Yes, no, varies and unavailable come from offline probes and lowering checks. Node means the host supplies the operation. A blank declaration says nothing about support. Use `roost node capabilities` and `roost storage capabilities` on the actual fleet.
- **Tests** count positive behavioral links in the selection. A contract checks the plan or specification. A refusal checks that an invalid or unsupported request is rejected. One case can check both success and refusal. Conditional branches and contracts alone leave a gap in `--missing-tests`.
- **Results** are observations from individual executions. There are none until you run tests or load reports. A skipped test, an unconfirmed conditional branch or a cached build cannot establish a pass. The fake exercises a simulation. A test under TCG exercises emulation. A host check may never boot a guest.

Use an exact target to see gaps for one configuration. `--backend qemu` includes multiple accelerators. `--target any` selects backend-independent checks. A directed pair, such as `'vz-arm64>hvf-arm64'`, describes both ends of a move or switch. Quote it in a shell. Tests that exercise both directions have two links and run once per suite and build variant.

## Running tests and saving evidence

```sh
just features --target fake-x86_64 --feature lifecycle.pause --run --report target/pause.json
just features --target kvm-x86_64 --feature vm.snapshot.restore --run --report target/linux.json
just features --test paused_guest_outlives_the_daemon_and_restarts --target kvm-arm64
```

Inspect the selection first. A feature filter includes its children. Use `--test` with the exact name, including Rust modules, to narrow the selection. A full run can be expensive. Physical suites require an explicit `--env physical`. An incompatible target is recorded as skipped and returns a failing command. A runtime skip can be normal, for example when a refusal check finds that the host offers the feature. A run with only skips fails. The report includes failures even if another suite cannot start.

For Apple silicon, prepare the [signed runtime and inputs](experiments/macos-lab.md). For example, run the following in the lab and copy the report to your laptop.

```sh
just features --target vz-arm64 --feature vm.snapshot.restore --run --report target/vz.json
just features --feature vm.snapshot.restore --results target/linux.json --results target/vz.json --json
```

Use a separate `--report` path for each run. The runner replaces that file on completion. It contains all `results` from the selected tests. If a case verifies only some of its claims on this host, a query for a missing claim will show a skip. You can still query the file for the other claims.

The JSON view includes `features`, `targets`, `tests`, `unmapped` and the selected `results`. For Rust tests, the package, Cargo target, test path and build requirements identify the assertion. The host architecture that compiles it can differ from the guest architecture in a target ID. If a build condition cannot be resolved, the scanner reports the claim at its source. Renamed tests, incompatible claims and old reports that leave the binary ambiguous appear under `stale` and are excluded from the results. Each observation preserves the case and its claims, execution mode, status, reason, duration in milliseconds, start time in Unix seconds, driver OS and architecture, source revision and whether binaries or external fixtures were supplied (`prebuilt`). A dirty or unknown revision and prebuilt binaries limit reproducibility. The revision identifies the checkout running the tests. It cannot identify a separately built daemon. Raw guest output is excluded. Use the printed command to investigate a failure.

SQLite reads that JSON for a question that no filter answers. This one counts the tests on each configuration that check that a feature is refused.

```sh
just features --json > target/features.json
nix shell nixpkgs#sqlite --command sqlite3 :memory: "SELECT feature.value, test.value ->> 'target', count(*)
  FROM json_each(readfile('target/features.json'), '$.tests') AS test, json_each(test.value, '$.refuses') AS feature
  GROUP BY 1, 2"
```

The runner groups exact selectors and prepares the Linux binaries and fixture union once. A fake-only selection usually needs no Nix images. For repeated local runs with trusted matching binaries, set absolute `ROOST_BIN_DIR` and `ROOST_FIXTURES` paths and point `ROOST_BUNDLE` at the corresponding bundle. Linux daemon and CLI tests require the failpoints build. On macOS the archive worker must sit beside both the daemon and proxy. The VZ agent proxy test requires a bundle with the agent initramfs. The EFI proxy tests also need `ROOST_EFI_DISK`. The old-proxy tests need a matching protocol 2.0 fixture.

Before a Mac release, run `just dist-check` and the [image worker checks](experiments/image-worker.md#reproduce-the-checks) on Apple silicon with Darwin 27. The hosted build cannot establish hardware support. The Mac image tests in `just e2e macos` need the packaged `roost-image-worker` with its embedded guest beside the real `roostd`. HVF also needs `debian-arm64.qcow2` in `ROOST_FIXTURES`.

For the [image worker probes](experiments/image-worker.md#reproduce-the-checks), set `ROOST_IMAGE_WORKER_GUEST` to the compiled Wasm module, `ROOST_PACKAGED_DAEMON` to the packaged daemon beside its worker and `ROOST_CODEC_DEBIAN_QCOW2` to the [pinned ARM64 image](../crates/portable/image-codec/tests/fixtures/debian.rs). The Linux backup recovery script needs age 1.3 or later, OpenSSL, jq, zstd and GNU coreutils.

## Adding a feature or backend

1. Follow [the guide to features](features.md) for what to change. The catalogue reads capabilities, storage operations, API operations and commands from the product. If none of these describes a behavior, [name it where it is](#naming-a-behavior). Untested keys are visible immediately.
2. Put the assertion at the lowest level that can observe the behavior. Keep product-specific unit tests with their crates. Put reusable guest assertions in [checks](../crates/tests/checks/src) and real daemon scenarios in [e2e](../crates/tests/e2e). For example, the [snapshot helper](../crates/tests/e2e/src/snapshot.rs) checks the same typed VM and snapshot records on Linux and macOS. Each test supplies its own CLI invocation and verifies its own disk and firmware changes.
3. For a new backend, accelerator or architecture, follow [the steps below](#adding-a-backend-accelerator-or-architecture).
4. Regenerate changed reference data with `just schema`. Run `just test xtask features::` and the affected tests. Ignored scenarios and NixOS tests need claims. Ordinary tests can opt in. CI checks for lost coverage, and `just features --missing-tests` shows remaining gaps. Use `just lint`, `just test` and `just check` before handoff.

### Adding a backend, accelerator or architecture

The compiler and the tests ask for these steps, in this order. Skip those that your change doesn't need.

1. For a new backend, implement `Lower` in a crate below [crates/backends](../crates/backends). `just deps` asks for its layer in [layers.toml](../xtask/layers.toml).
2. Add the backend to `Backend` in [backends.rs](../crates/platform/hostfx/src/backends.rs) and run `cargo check --workspace --all-targets`. Every match that stops the build asks one question, such as which hosts can use the backend, what launchd starts for it and which lowerer the node probes.
3. For a new architecture, add it to `Arch` in [platform.rs](../crates/portable/types/src/platform.rs). The build then stops in `roost-types`, `roost-backup-core`, `roost-lower`, `roost-backend-qemu`, the tests of `roost-fleet` and matrix.rs. Run `just schema` afterwards.
4. Add a column for each accelerator and architecture in [matrix.rs](../crates/tests/conformance/tests/matrix.rs). Use the backend's own offers and include blocked and limited hosts. For standalone conformance, register the target with `Suite::new` in [main.rs](../crates/tests/conformance/src/main.rs). The bench supplies its architecture and host OS. Each column supplies `execution` and `host_os` for the runner. The matrix records `bench_os` for CI or explains why the target has no standalone cases. The small boot guest of these cases uses x86 instructions. Native ARM Linux and Apple tests use their own guests with the shared lifecycle assertions.
5. Run `just schema`, then `just test`. The selection tests check host support. The matrix orders the usable backends with the CLI default first for Nix and checks the accelerator and host metadata.

Nothing asks for the rest.

- **Column.** The node's test sees the accelerators that `Engine::probe` chooses by the backend and by whether the host has KVM, on the system that runs the test. Any other choice and an architecture that a backend begins to accept need a column without being asked.
- **Mac.** Two matches on `Runner`, which is in backends.rs, compile only there, in `roost-vmm-proxy` and in the telemetry of `roostd`. A backend that launchd does not start needs neither.
- **Programs.** A new VMM belongs in the bundle in [nix](../nix), in the list of programs in [facts.rs](../crates/platform/hostfx/src/facts.rs) and in the check of launches in [check.rs](../crates/portable/privd-proto/src/check.rs). Until then the node blocks the backend or refuses its launches.
- **Guide.** The tables in [the guide](guide/backends.md) are written by hand.
- **Architecture.** Add a new architecture explicitly to the guest agent in [report.rs](../crates/bin/agent/src/report.rs). `gather` in facts.rs refuses such a host, [`roost image`](../crates/bin/roost/src/image.rs) refuses its name, and [readback.rs](../crates/backends/qemu/src/readback.rs) needs its machine type.

A column compares reference configurations. Neither it nor an emulated probe enables a hardware pass. `just features --target ID --missing-tests` lists what no test shows for a target.

### Naming a behavior

Some behaviors are more than a command, an operation or a capability, such as one option of a request. Put a key on the field, variant, constant, type or function that decides about it.

```rust
/// How long the VM may exist, counted from its creation.
#[doc(alias = "vm.expiration")]
pub ttl_seconds: Option<u64>,
```

An alias in lower case with a dot is a feature key. Rustdoc finds the item by it, and any other alias means nothing to the catalogue. `just features --json` shows the file, the item and the first sentence of the documentation. If several items contribute to a behavior, name it on the main one. A second declaration of a key is an error, and so is a test that names an unknown key.

The scan reads source text, so it cannot follow an alias into a macro and reports it as an error. Use the type or function around the macro. A key that a macro takes as an argument or that `concat!` builds is out of its reach. A behavior that only Nix has gets a line in the comment at the top of its file, and nowhere else.

```nix
# feature agent.install: Installing the package starts the agent.
```

### The index of features and inputs

[The index](feature-index.json) lists feature keys, behavioral coverage, public API inputs, manifest and `node.toml` fields, and commands and arguments of `roost`, `roostd` and `roostop`. Clap supplies short and long options, aliases and accepted choices. Run `just schema` and review the new inputs to decide which deserve their own feature keys. The inventory includes macOS-only options even when generated on Linux.

The index leaves out environment variables, arguments of internal tools, the options written by hand in [nix/module](../nix/module), the content of `request` in exec, signed changes and invites, and the seed of the appliance.

### Linking a test

Keep the original Rust test and add its claims to the ignore reason. A clause names the asserted behaviors and the configurations that exercise them. For example, a test that restores a stopped VM and verifies that a running restore fails can use this attribute.

```rust
#[ignore = "e2e; shows vm.snapshot.restore on vz-arm64; refuses vm.snapshot.restore on vz-arm64"]
```

A test that `just test` already runs can opt in. Put each clause on a line of its own in the test's documentation.

```rust
/// shows roostop.overview on any
#[test]
fn fleet_charts_and_their_time_window_only_appear_on_overview() {
```

Only another clause or an empty line can follow a clause. A comment that reads like a claim but does not count is an error. In an ignore reason only a semicolon separates claims. After a comma one is part of the reason, and nothing says so. To see what a test shows, use its name with the modules around it.

```sh
just features --test tests::fleet_charts_and_their_time_window_only_appear_on_overview
```

List space-separated keys after `shows` or `refuses`. List space-separated targets after `on`. Only name behavior the test asserts. List multiple targets only when the test checks all of them in one invocation or when their native host architectures are mutually exclusive. If a host-dependent branch might not execute, put that claim in a separate clause ending in `when conditional`.

Name required external artifacts with their `ROOST_*` variables in the ignore reason before the first semicolon, as in `#[ignore = "requires ROOST_FIXTURE; shows image.inspect on any"]`. The runner reports a skip listing any unset or empty variables. The JSON field `needs_env` lists all required names. Reports with a single string or null remain readable. If the required fixtures have changed, older results appear under `stale` because they do not record the same prerequisites.

Keep a suite's Linux image inputs on its `//! fixtures:` line. The feature runner skips those inputs for `any` and all-fake cases. Use `when xorriso` or `when roost-bundle` to request just that input. A named package probe can require its own build feature and tools.

The [scanner](../xtask/src/features/scan.rs) follows the modules of every crate, including those for another system or build feature. It takes the Cargo package and binary, suite, features, host system and architecture from there, so a new test file needs no registration. `just check` compares the names that it derives with the tests in a Linux build, and an ignored test that only one of the two has is an error. The forward check skips tests for macOS, another architecture or a specific build feature set. A workspace build can enable features absent in a package-only run. Nothing notices an ordinary test that only `include!` or a macro brings in. An ignored test without claims is an error. If another test starts an ignored one by name as a helper process, begin its reason with `only started`. The catalogue never lists or runs a helper.

The scan has to tell what an attribute belongs to, so an ignored test or a claim inside a macro call, a function body or a `cfg_attr` is an error. Use a positive `target_os` condition for `macos` or `linux` and a positive `target_arch` condition for `aarch64` or `x86_64`. The scanner rejects ambiguous conditions and claims that no supported host can run.

A [NixOS test](../nix/tests) has the same clauses in the comment at the top of its file, each on a line of its own. The file name is the test name, and a file without a clause is an error. A clause anywhere else is an error. Link only unconditional assertions in a NixOS build.

```nix
# A host starts VMs before its daemon can tell it who owns them.
#
# shows vm.move vm.autostart on tcg-x86_64>tcg-x86_64
{ pkgs, roost }:
```

A VMM conformance scenario lists prerequisite capabilities in brackets. For example, `pause_stops_the_guest [SerialConsole, Pause] shows [Pause]` needs the console to observe pause. It proves pause. The focused `--cap` command selects the primary witnesses. Additional assertions and refusals are searchable through `just features`. Runtime offers narrow the claims in a result. Use `just conformance kvm-x86_64 --list` for one exact target and `just e2e snapshots` to run a whole integration suite directly. The short form `just conformance qemu` uses the first QEMU column with standalone cases in `catalogue.json`. The runner, CI and `just features` use exact IDs.

### Retiring a feature or an input

CI checks each feature and target separately for positive and refusal claims. A physical run, a virtual environment and a host-only check are distinct. Contracts and conditional claims do not count. Renaming a test or moving its assertions to another suite is fine. A feature can start without tests. If a target loses its last positive or refusal claim, replace the coverage or explain the decision in the commit and add the trailer printed by CI, such as `Retires-Coverage: shows vm.start on kvm-x86_64`. Retiring the feature covers its claims too. Use `--target ID --missing-tests` to check gaps on a platform.

CI fails if a feature or an input disappears from [the index](feature-index.json) and no commit says so. [retired-features](../scripts/retired-features) looks at everything since the branch left main, and on main at what a push brought. Commit first to run it yourself. To compare with another commit, pass it as the base. This is what it says if a move can't be cancelled any more.

```console
$ scripts/retired-features
Comparing 468420edc9ba0a76d578a24534c50778a09edb16 with e3b17ac5167be5912b1c8017c2bf000dcd2ea957.
311 features and 2087 inputs before, 310 and 2085 after.
Gone, and no commit message says so. If it is intended, end one with this paragraph:
  Retires-Feature: vm.move.cancel
  Retires-Input: roost vm move --cancel
  Retires-Input: vm.move cancel
See 'Retiring a feature or an input' in docs/testing.md.
```

Add the lines to the message of the commit that removes them, without the blanks before them. Say above them what replaces the feature and what became of the tests that showed it.

```text
Let a move end by itself

A move that finds no room now gives up within a minute, so nobody has to
cancel it. The test that cancelled one now waits for that.

Retires-Feature: vm.move.cancel
Retires-Input: roost vm move --cancel
Retires-Input: vm.move cancel
```

An input or a feature with a new name is retired under its old one. A line about something that did not go is an error too, so remove it if you bring the input back.

Keep the lines when you squash. They count anywhere in a message, but only in a paragraph where every line has the form `Key: value`. A sentence that quotes one doesn't retire anything.

On main it is too late to change a message. A push fails there if a squash dropped the lines, or if two branches retired the same input. If the loss was a mistake, bring the input back. Otherwise leave that one run red. The next push is compared with the main that it finds.

## Multiple nodes

Local tests can join two disposable instances after creating the VM. The shared handle uses the Roost client and checks the VM ID, owner, stopped state, locks and dry-run resource version. Tests that check CLI behavior or disk contents keep those observations next to the scenario.

```rust
let lab = Lab::pair(&home, &attic).await?;
let vm = lab.vm(id);
vm.preflight(from, to).await?;
```

`just vm moving` exercises recovery after a power loss in two NixOS VMs. The test bundle uses TCG for the one-vCPU guest. A successful Nix derivation has status `built` because Nix may reuse its output.

For a physical lab, prepare a dedicated context, two online physical x86 Linux nodes offering KVM and an unprotected disposable stopped VM with autostart disabled. Set `ROOST_TEST_CONTEXT`, `ROOST_TEST_FROM`, `ROOST_TEST_TO` and `ROOST_TEST_DISPOSABLE_VM` to the saved context, node selectors and VM ID. Confirm distinct physical machines with `ROOST_TEST_PHYSICAL_PAIR=1`. The harness checks the node IDs and each node's own status. Only the operator can attest that the machines are separate.

```sh
just features --env physical --test preflight --run --report target/preflight.json
```

The following command moves the disposable VM and attempts to return it. A failure can leave it on the destination or locked. Inspect the VM and the operation before retrying.

```sh
ROOST_TEST_ALLOW_MOVE=1 just features --env physical --test stopped_round_trip --run --report target/pair.json
```

This verifies a stopped transfer and return. It does not validate live migration or guest data integrity. A future running transfer can reuse the endpoint selection and client while supplying its own assertions.
