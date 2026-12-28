# Migrating Roost to resource and action declarations

**Implementation handoff · planned, no product changes yet.** Read the [design and worked examples](feature-proposal.md) first. [How features get built](features.md) describes the starting code. The [completed test rollout](test-plan.md) supplies the runner, lab and evidence model for this work.

The goal is a shorter path from a user request to the code and tests that implement it. Finish the migration across the workspace. A successful snapshot pilot is the first checkpoint.

## Starting the implementation

Start a fresh implementation branch from a revision containing both documents. Record its base, respect existing worktrees and preserve unrelated changes. Use the project's MIT OR Apache-2.0 licensing, dependency rules and [allowlist](../deny.toml). Exclude Proxmox and other AGPL dependencies, including copied code and generated templates. Work from Roost's own types, behavior and tests. No new web framework, ORM, authorization service or runtime plugin loader.

One integrator owns the shared Rust interfaces, root module lists, compatibility shims, generated artifacts and final verification. Parallel agents can own disjoint families, including their callers and tests. Use separate worktrees when writing concurrently. Keep each change buildable, include its tests, and have a separate reviewer inspect every related batch. Fold fixes into their logical commits. Keep this page current with the base, completed steps, measurements, outstanding regressions and hardware gaps. Keep bulky reports in `target/`.

### Starting inventory

Measured at `1ae959334`. Recompute at the implementation base. Counts help find omissions. Compare identities, shapes and links as well.

| Inventory | Starting point | Independent comparison |
| --- | --- | --- |
| HTTP | 137 operations on 98 paths, including 15 node-only operations | Checked-in [OpenAPI](../crates/portable/api/openapi.json), registered handlers, route walk and guest filter |
| CLI | 135 visible runnable paths under `roost`, 43 matching API IDs exactly | [Command inventory](../crates/bin/roost/commands.json), actual Clap trees, help and completion fixtures |
| Repeated operations | 14 collections, 56 list/get/put/delete operations | [Collection bindings](../crates/portable/api/src/ops.rs#L932-L947), manifest and convergence tests |
| Access | 52 privileges, five built-in roles | [Role expectations](../crates/portable/auth/src/privilege.rs), permitted and refused requests and audit outcomes |
| Catalogue | 310 keys, including 59 hand-listed workflows, 27 backend and 10 storage capabilities | `just features --json`, including empty features, test links and filters |
| Test inventory | 340 case records, seven single-target entries including TCG | Compare full case identities, paired targets in order, conditions, outcomes and gaps. Records describe cases independently of test execution. |

## What simpler means

Require a before-and-after patch for each of these common edits. Count hand-written sites and compare related tests separately. Generated output never counts as a saving.

| Change | Expected work after migration |
| --- | --- |
| Add a plain action to an existing family | Describe it once beside its types. Bind and implement it in the daemon module. Add CLI behavior only if exposed there. Tests and docs follow those owners. No new global registration. |
| Add a mode like a move preview | Change the input and behavior, expose it in the CLI if applicable and name the independent behavior locally. No change to the route, backend matrix or reporting code. |
| Change a permission requirement | Update its local declaration or condition, then review the generated permission diff and independent denial tests. |
| Offer an existing capability on a new target | Extend the owner’s probe and offer, reuse its scenario and verify the resulting target. No API or feature-key change. |

The integrated diff should reduce total manually maintained definitions and places to edit. Include any new support code and exceptions. If a helper just relocates duplication or makes the next edit harder, remove it before expanding.

## Sequence and review gates

### 0 · Freeze behavior and identify all owners

Three investigations can run concurrently.

- **Contracts.** Save the complete method, path, parameters, authentication, policy, scope, payload, headers, versions, status, reply and manifest behavior per operation. Capture generated schemas, Nix options, signed forms and existing public Rust entry points. Check route precedence where literals and placeholders overlap. Inventory every caller of `Op`, `OPS`, `Collection`, `Kind` and `Permit`, including raw clients and guest proxies.
- **Interfaces.** Walk built Clap commands, including runnable parents, flags, choices, aliases, positional arguments, globals, defaults, conflicts, environment precedence, hidden compatibility forms and completions. Include user-facing binaries beyond `roost`, configuration, Nix, guest and terminal interfaces. Record which generated artifacts the website and packaging consume. Classify private protocols separately.
- **Behavior.** Save JSON before any rename, a selection of current evidence reports and the exact test list. Capture decisions from existing role, route, admission, manifest, redaction and guest isolation tests. Record actual privilege and target pairs at preliminary and final decisions, including sub-operations. Exercise delete-on-expiry for `vm.put` and `vm.patch`, compare `backup.restore` with clone, and trace `grant.put` through service escalation checks. Pin direct and delegated callers. Inventory names shared by CLI and API, especially `backup.open`. Measure the representative edits and feedback costs below.

Freeze a reviewed test fixture from the base revision with every operation's authentication, node restrictions, privilege, target, alternate, guest exposure, scope, read rule and ordered uses. Keep it out of production and automatic regeneration. The route walk derives some expectations from the declarations. Use the fixture to catch changes that could pass that walk. Compare actual checks and published metadata separately. Resolve any real policy or metadata correction in its own reviewed commit before enforcing parity for that family. Retain independent decision tests after the migration fixture retires.

Use the existing [route walk](../crates/bin/roostd/tests/route_walk/main.rs#L33-L45) for the baseline. It links the daemon library without `cfg(test)`. Add a temporary, non-default `roostd` feature for a request-local recorder at [the authorization call](../crates/bin/roostd/src/api/call.rs#L303-L344). Run `cargo nextest run -p roostd --features trace-authorization --test route_walk` at baseline and after each migration batch. Capture the operation, phase, primary and ordered additional checks and decision for synthetic fixtures only. Cover open calls, leases and sub-operations. Keep the recorder out of release builds and delete it at cleanup.

Inventory every production authorization entry point. For fleet admission, fleet visibility and guest reach, use tests in their own crates with independent expected requests and outcomes. Exercise both allowed and denied cases, including a grant with different read and power rights. Use [intentionally incomplete permits](../crates/bin/roostd/tests/route_walk/permits.rs#L16-L45) for service verification and [grant fixtures](../crates/portable/auth/src/handout.rs#L751-L784) for delegation. Verify audit events separately. A verdict cannot show every check that led to it.

Add negative tests for an omitted action, duplicate route or handler, unindexed public input, bad feature reference and stale exemption. During migration, account for unmigrated families against this baseline. A new item cannot enter the old side silently.

### 1 · Deliver snapshots through the whole system

Implement the smallest common machinery needed by `vm.snapshot.list`, `create`, `restore` and `delete`. Move the existing declarations, request metadata and daemon bindings into their owning modules. Keep the CLI confirmation, two-step read/write sequence and output. Keep the node's storage and state checks. Derive the first permission table and browsable feature entries, with all existing evidence links. Delete each displaced declaration in the same change.

The old and new families contribute to one ordered operation slice during migration. Preserve the original ordering until the implicit read lookup is gone and method and path overlap checks prove dispatch is independent of order. A typed re-export may keep old callers building. There must be one registered descriptor and one execution path per action. No duplicate writes or shadow requests to compare behavior.

**Exit.** Require byte-identical OpenAPI, schema and Nix outputs. Compare the four HTTP contracts, CLI behavior, audit, manifests and public feature IDs. Exercise missing and stale versions, wrong VM or operation in the reply, confirmation refusal, multiple pools with access to only one, UEFI storage, rejection while running and the deletion path after loss of pool support. Preserve restore, restart, disk contents and identity checks on applicable targets. Inspect the actual contributor diff for the fourth action before widening the abstraction.

### 2 · Prove the hard cases before generalizing

These slices may proceed in parallel once the pilot interfaces settle. Each removes its legacy source.

| Slice | Validate before merging |
| --- | --- |
| `vm.move` | Normal, dry run, cancel, switch, recovery and incompatible inputs. Verify conditional privileges, same signed request on both nodes, independent policy decisions, denial without revealing hidden objects, failure and refusal evidence. No extra guest boots for metadata. |
| VM changes and copies | Trace calculated checks through create, PUT, PATCH, clone and restore beside an existing VM. Preserve guest limits and the order of checks for spec changes and expiry. Compare direct and fleet admission on the same request with different local state. Include requests needing several checks on different objects. |
| Users, groups and roles | Collapse repeated collection patterns alongside the Rust types. Verify caller visibility, full-object read checks, PUT and DELETE differences, manager and version behavior, manifest ownership, Nix and generic CLI helpers. |
| Raw traffic | Drive one upload, download, event watch and console upgrade through the new registrations. Exercise chunking, two events in one read, duplex data, EOF, cancellation, backpressure and error mapping. |
| Non-HTTP behavior | Use VM expiration, one global CLI option, one guest action and one `roostop` view. Prove discovery of inputs, shared fields, aliases, choices and a feature with zero tests. |

**Exit.** Have an independent reviewer trace a permission change and a new option from declaration to test. Review the simplification measurements. If the common path has gained a second list or a second parser, revise it here. Before freezing the interfaces, demonstrate that raw privilege pairs cannot reach a migrated final permit, that a missing required input fails compilation, and that wrong targets and incorrect conditions fail independent tests. Distribute the remaining families only once these checks pass.

### 3 · Finish the workspace by family

Each row is a work package. Migrate declarations, handlers, consumers, dependencies, registrations, CLI links, docs and tests together. Include the pilot families in the final reconciliation. Split packages as needed. Give edits to shared modules to one owner at a time.

| Owner | Remaining scope and exceptional behavior |
| --- | --- |
| VM and execution | All `vm.*`, `placement.*`, `operation.*` and [`noderpc.move`](../crates/bin/roostd/src/api/moving.rs#L72). Placement, fanout, version retries, streaming, user data, power, credentials, patch, rename and clone. Coordinate VM backup handlers with the backup owner. |
| Storage and backups | `image.*` including node-only content, `storage.*`, `volume.*`, `backup.*` including keys. Preserve streaming digests, offline recovery and key boundaries. |
| Identity and access | `access.*`, `project.*`, `user.*`, `group.*`, `role.*`, `acl.*`, `token.*`, `device.*`, `key.*`, `grant.*`, `invite.*`, `audit.*` and `whoami.*`. Include bindings, alternate targets, revocation, ceilings and delegation. |
| Fleet and system | `node.*`, `fleet.*`, `relay.*`, `settings.*`, `roster.*`, `noderpc.*` except `noderpc.move`, `self.*`, `event.*`, `telemetry.*`, `version.*` and `openapi.*`. Include special callers, guest leases, guest reach, fleet admission and visibility, internal routes and upgrade protocols. |
| CLI and applications | Reconcile the entire `roost` tree, including composite and offline commands, apply, login, context, shell, sandbox and completions. Cover `roostd`, `roostop`, appliance, proxy, agent and helper surfaces. Public behaviors need owners even without an HTTP operation. |
| Configuration and capabilities | Manifest, convergence, spec, settings, schema export, Nix options, guest protocols, backend and storage offers, host conditions, fake and emulated targets. Preserve exhaustive field checks and scenario requirements. Align names between [dispatch](../crates/daemon/node/src/platform.rs#L148-L161), lowerers and conformance, including unavailable backends and macOS QEMU/HVF selection. Check that a new target appears automatically in the relevant matrices. |
| Tooling and consumers | [CI workflows](../.github/workflows/ci.yml), `xtask`, test discovery, feature reports, conformance catalogue, developer commands, website, guide generation, examples, packaging and fixtures. Cover every hand-listed workflow and test source. Include new scanned inputs and generated pages in [Nix test sources](../nix/rust.nix#L75-L80) and [changed-test selection](../scripts/changed-tests). |

Run the retirement check once in CI. Fetch sufficient history in that job only. Compare pull request heads with their merge base against the target, existing branch pushes (including `main`) with the event's previous tip, and new branches with their merge base against `main`. Require an explicit comparison base for a manual run. Fail clearly on an unavailable base. Test a silent removal, a reviewed retirement and a stale exception. Bootstrap the first inventory against the frozen baseline.

Track the remaining migration work as a shrinking subset of the frozen baseline. Every operation ID, command path, workflow key, backend offer and test claim must be accounted for by exactly one owning work package. Readers may be shared. Resolve collisions before merging. Add new resources directly through the new declarations.

**Exit per family.** Compare old and new inventories in both directions. Show which repeated definitions disappeared. Exercise a successful case and relevant refusals through the real entry point, plus service checks where applicable. Include targets and conditions in comparisons. New public inputs must fail the completeness check when missing from the generated inventory. Merge only after independent review.

### 4 · Remove migration code and publish

- Remove the monolithic operation list, duplicate collection listings, manifest classification tables, manual workflow array, fixed scanner file lists, `nix/tests/evidence.toml` once every claim has moved into its test, superseded adapters, temporary aliases, the recorder and its feature, and migration allowances. Preserve external compatibility through a single definition where required. Eliminate obsolete exports, fixtures and dependency edges. Search for stale ID switches, copied lists, raw route literals and manual flag dictionaries. Keep independently specified behavioral expectations.
- Generate the complete GitHub feature and permission reference. Verify links, current schemas, canonical help, evidence lookup, report compatibility and the website from a clean checkout. Document the shortest authoring paths in [the guide](features.md), [testing instructions](testing.md) and `CLAUDE.md`. Include one optional SQLite query over the JSON for agents. Avoid a database dependency.
- Review the complete diff with independent architecture and authorization reviewers. Attach a final inventory reconciliation, performance comparison and hardware record here. Remove the temporary migration allowances after the permanent drift, retirement and coverage checks pass. Show that removing an untested key still fails after regeneration and adding a new public option changes the inventory.

### Parallel integration

After the snapshot pilot, give each slice exclusive ownership of its family files. The integrator lands shared changes first, coordinates edits in adjacent modules, regenerates shared outputs once per integration point and verifies each merged batch. Branch the broad migration packages from the reviewed second checkpoint. Assign shared files to the integrator and family files to their owners. The CLI, configuration and tooling owners supply shared helpers and tests. Keep the implementation branch usable after every merge. If a batch fails, revert that migration as one logical unit and fix it against the last green contract. Never carry two live dispatch paths.

## Verification budget and completion

Record cold and warm runs separately on the same host and toolchain. Measure a no-op build, a leaf CLI edit, an action or policy edit and a public request field edit. Compare elapsed time, rebuilt crates, handwritten source including macro definitions, per-feature hand-edited files, repeated facts, dependencies, guest starts and time to get an offline answer. Include the one-time machinery in the total. Run the warmed catalogue at least three times and report a median. Compare before/after contributions for a typical collection, a move option, a permission rule and a new backend offer. Investigate regressions before expanding the pattern. A shorter declaration that hides more registration work elsewhere is a failed simplification.

| Frequency | Checks |
| --- | --- |
| While editing | Focused package tests, `just fast` when applicable, `just features --feature vm.snapshot` and `just features --feature vm.move --target 'fake-x86_64>fake-x86_64'`. Discovery should work offline with zero guest boots. |
| Per logical commit | Relevant drift, compile and negative tests, `just lint` and `just test`. Regenerate affected files with `just schema` and `just matrix`. Review actual differences before accepting any updated baseline. |
| Integrated batch | `just deps`, `just schema-check`, `just docs-check`, `just test-macos-helpers` and `just check`, including portable Wasm builds and license checks. Regenerate twice and require a clean diff. |
| Behavior and release | Follow [testing Roost](testing.md) for existing simulated, KVM, Apple silicon VZ/HVF, virtual and authorized physical-node suites. Reuse built products and shared labs. Cover native ARM64 KVM where available. Use ferrum if available for Apple silicon. Run the relevant full-platform checks on their actual hosts. |

Completion needs a single maintained pattern for every applicable owner, zero unexplained losses or legacy allowances, matching user-visible contracts, independent tests for policy changes and no manual catalogue bookkeeping for ordinary additions. Record unrun cases by exact target and reason. A declaration, simulation, emulation, skip or cache hit provides no real-hardware observation. No live migration work is part of this change.
