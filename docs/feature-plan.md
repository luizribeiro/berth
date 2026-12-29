# Migrating Roost to resource and action declarations

**The migration is done.** Every operation of Roost is declared once, beside its types, and the other lists about it come from there. [How features get built](features.md) says how to add something, and [the design](feature-proposal.md) says why it has this shape. The work began at `ec403936c`. [How it went](#how-it-went) has the decisions, the results and what is left.

What comes before that is the plan as it was, with some sentences cut. A note that begins with **Decided differently** says where the work left it. Sentences about the starting code are about commit `005cc0510`, and the links lead to the files as the migration left them. A file without a link is gone or no longer has this, and `git show 005cc0510:<path>` shows it. The [completed test rollout](test-plan.md) supplied the runner, lab and evidence model for this work.

The goal was a shorter path from a user request to the code and tests that implement it, across the whole workspace. A successful snapshot pilot was the first checkpoint.

## Starting the implementation

Start a fresh implementation branch from a revision containing both documents. Record its base, respect existing worktrees and preserve unrelated changes. Use the project's MIT OR Apache-2.0 licensing, dependency rules and [allowlist](../deny.toml). Exclude Proxmox and other AGPL dependencies, including copied code and generated templates. Work from Roost's own types, behavior and tests. No new web framework, ORM, authorization service or runtime plugin loader.

One integrator owns the shared Rust interfaces, root module lists, compatibility shims, generated artifacts and final verification. Disjoint families can be done in parallel, each with its callers and tests. Keep each change buildable, include its tests, and have a separate reviewer inspect every related batch. Fold fixes into their logical commits.

### Starting inventory

Measured at `1ae959334`. Counts helped to find omissions. Identities, shapes and links were compared as well.

| Inventory | Starting point | Independent comparison |
| --- | --- | --- |
| HTTP | 137 operations on 98 paths, including 15 node-only operations | Checked-in [OpenAPI](../crates/portable/api/openapi.json), registered handlers, route walk and guest filter |
| CLI | 135 visible runnable paths under `roost`, 43 matching API IDs exactly | [Command inventory](../crates/bin/roost/commands.json), actual Clap trees, help and completion fixtures |
| Repeated operations | 14 collections, 56 list/get/put/delete operations | Collection bindings (`crates/portable/api/src/ops.rs`), manifest and convergence tests |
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

**Decided differently.** Places to edit went down for collections, operations and backends, but production code grew, see [the lines](#lines-and-times), because what makes the build or a test ask for a step was worth keeping, while two parts that only cost lines were cut.

## Sequence and review gates

### 0 · Freeze behavior and identify all owners

- **Contracts.** Save the complete method, path, parameters, authentication, policy, scope, payload, headers, versions, status, reply and manifest behavior per operation. Capture generated schemas, Nix options, signed forms and existing public Rust entry points. Check route precedence where literals and placeholders overlap. Inventory every caller of `Op`, `OPS`, `Collection`, `Kind` and `Permit`, including raw clients and guest proxies.
- **Interfaces.** Walk built Clap commands, including runnable parents, flags, choices, aliases, positional arguments, globals, defaults, conflicts, environment precedence, hidden compatibility forms and completions. Include user-facing binaries beyond `roost`, configuration, Nix, guest and terminal interfaces. Record which generated artifacts the website and packaging consume. Classify private protocols separately.
- **Behavior.** Save JSON before any rename, a selection of current evidence reports and the exact test list. Capture decisions from existing role, route, admission, manifest, redaction and guest isolation tests. Record actual privilege and target pairs at preliminary and final decisions, including sub-operations. Exercise delete-on-expiry for `vm.put` and `vm.patch`, compare `backup.restore` with clone, and trace `grant.put` through service escalation checks. Pin direct and delegated callers. Inventory names shared by CLI and API, especially `backup.open`. Measure the representative edits and feedback costs below.

Freeze a reviewed test fixture from the base revision with every operation's authentication, node restrictions, privilege, target, alternate, guest exposure, scope, read rule and ordered uses. Keep it out of production and automatic regeneration. The route walk derives some expectations from the declarations. Use the fixture to catch changes that could pass that walk. Compare actual checks and published metadata separately. Resolve any real policy or metadata correction in its own reviewed commit before enforcing parity for that family. Retain independent decision tests after the migration fixture retires.

Use the existing [route walk](../crates/bin/roostd/tests/route_walk/main.rs) for the baseline. It links the daemon library without `cfg(test)`. Add a temporary, non-default `roostd` feature for a request-local recorder at [the authorization call](../crates/bin/roostd/src/api/call.rs). Run `cargo nextest run -p roostd --features trace-authorization --test route_walk` at baseline and after each migration batch. Capture the operation, phase, primary and ordered additional checks and decision for synthetic fixtures only. Cover open calls, leases and sub-operations. Keep the recorder out of release builds and delete it at cleanup, as was done.

Inventory every production authorization entry point. For fleet admission, fleet visibility and guest reach, use tests in their own crates with independent expected requests and outcomes. Exercise both allowed and denied cases, including a grant with different read and power rights. Use [intentionally incomplete permits](../crates/bin/roostd/tests/route_walk/permits.rs) for service verification and [grant fixtures](../crates/portable/auth/src/handout.rs) for delegation. Verify audit events separately. A verdict cannot show every check that led to it.

Add negative tests for an omitted action, duplicate route or handler, unindexed public input, bad feature reference and stale exemption. During migration, account for unmigrated families against this baseline. A new item cannot enter the old side silently.

**Decided differently.** Nobody listed the public Rust entry points or every caller of `Op`, because only this workspace uses `roost-api` and the compiler names them after a change.

### 1 · Deliver snapshots through the whole system

Implement the smallest common machinery needed by `vm.snapshot.list`, `create`, `restore` and `delete`. Move the existing declarations, request metadata and daemon bindings into their owning modules. Keep the CLI confirmation, two-step read/write sequence and output. Keep the node's storage and state checks. Derive the first permission table and browsable feature entries, with all existing evidence links. Delete each displaced declaration in the same change.

The old and new families contribute to one ordered operation slice during migration. Preserve the original ordering until the implicit read lookup is gone and method and path overlap checks prove dispatch is independent of order. A typed re-export may keep old callers building. There must be one registered descriptor and one execution path per action. No duplicate writes or shadow requests to compare behavior.

**Exit.** Require byte-identical OpenAPI, schema and Nix outputs. Compare the four HTTP contracts, CLI behavior, audit, manifests and public feature IDs. Exercise missing and stale versions, wrong VM or operation in the reply, confirmation refusal, multiple pools with access to only one, UEFI storage, rejection while running and the deletion path after loss of pool support. Preserve restore, restart, disk contents and identity checks on applicable targets. Inspect the actual contributor diff for the fourth action before widening the abstraction.

**Decided differently.** The permission table came as [one generated page](permissions.md) after the last family, because only then all rules had one form. Features have no pages to browse, because `just features` shows them with their evidence and works offline. Nobody kept the diff for the fourth action, because each kind of addition was [tried and counted](#files-by-hand) later.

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

Each row is a work package. Migrate declarations, handlers, consumers, dependencies, registrations, CLI links, docs and tests together. Include the pilot families in the final reconciliation. Split packages as needed.

| Family | Remaining scope and exceptional behavior |
| --- | --- |
| VM and execution | All `vm.*`, `placement.*`, `operation.*` and [`noderpc.move`](../crates/bin/roostd/src/api/vm/moving.rs). Placement, fanout, version retries, streaming, user data, power, credentials, patch, rename and clone. |
| Storage and backups | `image.*` including node-only content, `storage.*`, `volume.*`, `backup.*` including keys. Preserve streaming digests, offline recovery and key boundaries. |
| Identity and access | `access.*`, `project.*`, `user.*`, `group.*`, `role.*`, `acl.*`, `token.*`, `device.*`, `key.*`, `grant.*`, `invite.*`, `audit.*` and `whoami.*`. Include bindings, alternate targets, revocation, ceilings and delegation. |
| Fleet and system | `node.*`, `fleet.*`, `relay.*`, `settings.*`, `roster.*`, `noderpc.*` except `noderpc.move`, `self.*`, `event.*`, `telemetry.*`, `version.*` and `openapi.*`. Include special callers, guest leases, guest reach, fleet admission and visibility, internal routes and upgrade protocols. |
| CLI and applications | Reconcile the entire `roost` tree, including composite and offline commands, apply, login, context, shell, sandbox and completions. Cover `roostd`, `roostop`, appliance, proxy, agent and helper surfaces. Public behaviors need owners even without an HTTP operation. |
| Configuration and capabilities | Manifest, convergence, spec, settings, schema export, Nix options, guest protocols, backend and storage offers, host conditions, fake and emulated targets. Preserve exhaustive field checks and scenario requirements. Align names between [dispatch](../crates/daemon/node/src/platform.rs), lowerers and conformance, including unavailable backends and macOS QEMU/HVF selection. Check that a new target appears automatically in the relevant matrices. |
| Tooling and consumers | [CI workflows](../.github/workflows/ci.yml), `xtask`, test discovery, feature reports, conformance catalogue, developer commands, website, guide generation, examples, packaging and fixtures. Cover every hand-listed workflow and test source. Include new scanned inputs and generated pages in [Nix test sources](../nix/rust.nix) and [changed-test selection](../scripts/changed-tests). |

Run the retirement check once in CI. Fetch sufficient history in that job only. Compare every branch with its merge base with `main`, because rebased branches are normal here and their previous tip is often gone. Compare a push to `main` with the event's previous tip. A manual run can name another base. Fail clearly on an unavailable base. Test a silent removal, a reviewed retirement and a stale exception. Bootstrap the first inventory against the frozen baseline.

Track the remaining migration work as a shrinking subset of the frozen baseline. Every operation ID, command path, workflow key, backend offer and test claim must be accounted for by exactly one owning work package. Readers may be shared. Resolve collisions before merging. Add new resources directly through the new declarations.

**Exit per family.** Compare old and new inventories in both directions. Show which repeated definitions disappeared. Exercise a successful case and relevant refusals through the real entry point, plus service checks where applicable. Include targets and conditions in comparisons. New public inputs must fail the completeness check when missing from the generated inventory. Merge only after independent review.

**Decided differently.** Nobody kept such a list for command paths, keys, offers and claims, because comparing both inventories at the end accounts for them without one.

### 4 · Remove migration code and publish

- Remove the monolithic operation list, duplicate collection listings, manifest classification tables, manual workflow array, fixed scanner file lists, `nix/tests/evidence.toml` once every claim has moved into its test, superseded adapters, temporary aliases, the recorder and its feature, and migration allowances. Preserve external compatibility through a single definition where required. Eliminate obsolete exports, fixtures and dependency edges. Search for stale ID switches, copied lists, raw route literals and manual flag dictionaries. Keep independently specified behavioral expectations.
- Generate the complete GitHub feature and permission reference. Verify links, current schemas, canonical help, evidence lookup, report compatibility and the website from a clean checkout. Document the shortest authoring paths in [the guide](features.md), [testing instructions](testing.md) and `CLAUDE.md`. Include one optional SQLite query over the JSON. Avoid a database dependency.
- Review the complete diff with independent architecture and authorization reviewers. Attach a final inventory reconciliation, performance comparison and hardware record here. Remove the temporary migration allowances after the permanent drift, retirement and coverage checks pass. Show that removing an untested key still fails after regeneration and adding a new public option changes the inventory.

**Decided differently.** For features, the reference is the output of `just features` and [the index](feature-index.json), for the reason at stage 1.

### Parallel integration

After the snapshot pilot, each slice has one owner for its files, and shared changes land first. Regenerate shared outputs once per integration point. Keep the implementation branch usable after every merge. If a batch fails, revert that migration as one logical unit and fix it against the last green contract. Never carry two live dispatch paths.

## Verification budget and completion

Record cold and warm runs separately on the same host and toolchain. Measure a no-op build, a leaf CLI edit, an action or policy edit and a public request field edit. Compare elapsed time, rebuilt crates, handwritten source including macro definitions, per-feature hand-edited files, repeated facts, dependencies, guest starts and time to get an offline answer. Include the one-time machinery in the total. Run the warmed catalogue at least three times and report a median. Compare before/after contributions for a typical collection, a move option, a permission rule and a new backend offer. Investigate regressions before expanding the pattern. A shorter declaration that hides more registration work elsewhere is a failed simplification.

| Frequency | Checks |
| --- | --- |
| While editing | Focused package tests, `just fast` when applicable, `just features --feature vm.snapshot` and `just features --feature vm.move --target 'fake-x86_64>fake-x86_64'`. Discovery should work offline with zero guest boots. |
| Per logical commit | Relevant drift, compile and negative tests, `just lint` and `just test`. Regenerate affected files with `just schema` and `just matrix`. Review actual differences before accepting any updated baseline. |
| Integrated batch | `just deps`, `just schema-check`, `just docs-check`, `just test-macos-helpers` and `just check`, including portable Wasm builds and license checks. Regenerate twice and require a clean diff. |
| Behavior and release | Follow [testing Roost](testing.md) for existing simulated, KVM, Apple silicon VZ/HVF, virtual and authorized physical-node suites. Reuse built products and shared labs. Cover native ARM64 KVM where available. Use a Mac for Apple silicon if available. Run the relevant full-platform checks on their actual hosts. |

Completion needs a single maintained pattern for every applicable owner, zero unexplained losses or legacy allowances, matching user-visible contracts, independent tests for policy changes and no manual catalogue bookkeeping for ordinary additions. Record unrun cases by exact target and reason. A declaration, simulation, emulation, skip or cache hit provides no real-hardware observation. No live migration work is part of this change.

## How it went

The code of the migration ends at `4f630a9f2`. "Before" is `ec403936c`, and "after" is that commit unless a line says otherwise.

### What each stage brought

| Stage | What came of it |
| --- | --- |
| 0 | An inventory of the starting code, and a recorder that wrote down every permission decision of the route walk. It compared each family before and after its move, and it is gone. |
| 1 | Snapshots, declared once beside their types. |
| 2 | Moves, all that creates, changes or copies a VM, users, groups and roles, transfers and streams, and the first inputs without an operation. The review of this checkpoint planted about 50 faults. Two went unnoticed, and tests find them now. |
| 3 | Every other operation and command, the settings of nodes and fleets, backends and targets, and claims in ordinary and NixOS tests. |
| 4 | Permanent tests in place of the recorder, [what each operation asks for](permissions.md), a guide for each kind of addition, and a check for retired features and inputs. |

### Decisions that matter to a change

- **Rules are data in the portable API.** An operation lists its rights in the order of the checks: on its target, on an object of a small enum beside it, on what a VM spec names, or outside the permit with a text that says on what. The API document and the permission page read the same list, so they can't differ from it.
- **The daemon finds the objects from facts.** An exhaustive `match` over that enum gives them, so a new object doesn't compile until a handler finds it. A right without an answer is an internal error, which the first test that gets there shows. A type that bound the facts to the handler at startup cost more than it gave.
- **A new field of a VM spec stops the build** until somebody says whether it names an object, and so does one of a request that names objects, see `6b0cd9017` and `9236be0cb`. Fields in groups such as `cpu` don't, so [the guide](features.md#a-new-field-of-a-vm-or-a-setting) says to add their right by hand.
- **One value says who makes a request and for whom,** and nothing in it has a default. A node is a kind of caller of its own.
- **Only a create and a plan carry what the spec demands of a grant.** A copy or a change with such a demand would be refused wrongly, even for root.
- **The list of operations is built at its first use.** A macro makes a module `ops` beside the types, so nobody keeps a list. The order of the declarations is free, because no two operations fit the same path.
- **The type of an entry in a manifest says whether its object has a project or data.** `roostd` remembers for every kind whether data may go. The ledger of the converger knows only VMs and volumes, and the build refuses a third kind with data until the ledger knows it.
- **A command with the name of an operation is for that operation** and needs no line about it. Others say what they are for. What a command asks for on the way is not written down, because it took links by hand and only repeated the code.
- **The index comes from the code.** CLI spellings and choices come from Clap, request inputs from schemas and coverage from test claims. A command links to its operations. Links never transfer credit for a test.
- **`backup.open` was one name for two behaviors.** Looking into a directory is `backup.open.directory` now.
- **Some expectations are written by hand on purpose.** Most tests of permissions read the declaration, so they follow a wrong one too. [op_table.rs](../crates/portable/api/tests/op_table.rs) says which right each operation takes, [order.rs](../crates/bin/roostd/tests/route_walk/order.rs) in which order, and [permits.rs](../crates/bin/roostd/tests/route_walk/permits.rs) that a service refuses the permit of another operation. Before the recorder went, 342 rules were broken one by one. A test other than the generated page failed for each that changes a decision.

### What users can see

Nothing that existed is lost. The inventories were compared in both directions.

| Inventory | Before | After |
| --- | --- | --- |
| Operations | 137 | 137, with the same methods, paths, types and statuses |
| Commands of `roost` | 135 | 135, with the same help and completions to the byte |
| Options for NixOS, manifest schema, stored forms | | The same to the byte |
| Feature keys | 310 | 314, adding `node.limits`, `backup.open.directory`, `roostop.once` and `roostop.demo` |
| Targets, and offers of backends | 7 and 162 | 7 and 162 |
| Cases in the catalogue, and their claims | 340 and 973 | 350 and 994 |

The OpenAPI document now marks `If-Match` as required on all three snapshot writes. The server checks for it after granting permission. The `x-roost-uses` inventory lists each additional right once, following the final permission check. Earlier checks can occur during routing or while resolving a request.

### Files by hand

Each addition was tried on both versions. Generated files are not counted. The brackets have code and tests.

| Addition | Before | After |
| --- | --- | --- |
| Collection with commands and a service | 22 (15 + 7) | 20 (10 + 10) |
| Operation with its command | 13 (7 + 6) | 11 (5 + 6) |
| Option of an operation | 4 (3 + 1) | 4 (4 + 0) |
| Right on the target of an operation | 2 (2 + 0) | 2 (1 + 1) |
| Right on another object | 2 (2 + 0) | 4 (2 + 2) |
| Command alone | 2 (1 + 1) | 2 (1 + 1) |
| Backend with a crate of its own | 11, of which nothing asked for 3 | 8, all of them asked for |

Collections, operations and backends take fewer files. An option, a command and a right on the target take as many as before. A right on another object takes two more, both of them tests. Before, a right had to be in a list and in the handler, and nothing compared the two. Now it is written once, and tests with their own expectation have to agree.

### Lines and times

**Collections, operations and backends have fewer places to edit, and there is more code.** Production code grew, most of all in the API and in `xtask`. For that, the build or a test asks for steps that somebody had to remember before. No dependency came in.

| Rust without comments and blank lines | Before | After |
| --- | --- | --- |
| Production code of all crates and `xtask`, with macros | 112056 | 114156 |
| of these, `crates/portable/api` | 3851 | 4800 |
| of these, `xtask` | 2358 | 3059 |
| Tests and what only they use | 113165 | 119036 |

The times are medians from one Linux machine with six build jobs, without incremental compilation. After an edit, the number of rebuilt crates follows the time.

| What | Before | After |
| --- | --- | --- |
| Build of the workspace from nothing | 61.8 s, 465 crates | 63.6 s, 465 crates |
| First answer of `just features` from nothing | 17.8 s | 18.8 s \* |
| Build without a change | 0.26 s, no crates | 0.26 s, no crates \* |
| Build after an edit of one command | 7.4 s, 1 crate | 7.6 s, 1 crate \* |
| Build after an edit of a right | 21.5 s, 23 crates | 22.2 s, 23 crates \* |
| Build after a new field of a request | 21.5 s, 23 crates | 22.2 s, 23 crates \* |
| Build of the tests after an edit of a condition in a handler | 10.8 s, 1 crate | 12.5 s, 1 crate \* |
| Tests of the catalogue, warm | 0.84 s | 3.4 s \*, or 1.3 s with the stronger form |
| `just features --feature vm.snapshot`, warm, median of five | 0.53 s, with 0.57 s of processor time | 0.48 s, with 4.4 s of processor time |

\* Measured before the parser of the catalogue was optimised. A stronger form of that made no difference to the builds of 23 crates. The first answer took 27.7 s with it, and was not measured with the present one.

### Checks

| Check | Result |
| --- | --- |
| `just test` | 2734 passed and 169 skipped in 77 s. Before, it was 2577 and 169 in 70 s. |
| `just lint`, `just deps`, `just schema-check`, `just docs-check`, `just wasm` | Clean |
| Everything generated twice, and the website from a clean checkout, before `6b0cd9017` | No difference and no broken link |
| `scripts/retired-features` | Nothing lost. In trials, it failed for a feature that no test shows and for an input. |
| `just check` | `nix flake check` passes for `x86_64-linux`, with 18 checks and the packages, in 22 minutes |
| Reviews of the whole difference for architecture and for authorization, by two independent reviewers, before `6b0cd9017` | No regression. Each of the 32 commits from there on was read by a reviewer too, but nobody looked at the whole again. |

### What ran where during the original migration

The targets and cases are those of the catalogue. A skipped case counts as not run.

| Target | Kind | Cases | Ran |
| --- | --- | --- | --- |
| `kvm-x86_64`, and pairs of it | Real hardware, both nodes on one machine | 108 and 5 | 74 and 3, passed |
| `vz-arm64` and `hvf-arm64` | Real hardware, macOS 27 | 28 and 17 | 3 and 2, passed |
| `vz-arm64>hvf-arm64` and back | Real hardware, both nodes on one Mac | 9 and 8 | 1 and 1, passed |
| `fake-arm64>vz-arm64` and back | One of the two nodes is simulated | 1 and 1 | 1 and 1, passed |
| `fake-x86_64`, and pairs of it | Simulated, without a guest | 119 and 8 | 119 and 8, passed |
| `tcg-x86_64`, and pairs of it | Emulated in NixOS VMs | 7 and 2 | 2 and 2, passed |
| `any` | No backend matters | 25 | 9, passed, three of them in `just test` |
| Pairs of `fake-arm64` | Simulated, without a guest | 1 | 1, passed |
| `kvm-arm64` | Real hardware | 4 | None, because there was no such machine |

Six tests with guests ran on the Mac, some of them for several targets: a snapshot and an encrypted restore with VZ and with HVF, a guest whose home node is simulated, and a move from VZ to HVF and back. Two of them, one for each backend, ran again on `e3afcbfe2`, but without the correction below. Only a build setting came after. The other four ran before `6b0cd9017`, 32 commits earlier. What needs no guest ran on `e3afcbfe2` too, without the four crates that are only for Linux: clippy passed, and of the tests 2625 passed and 10 failed. Nine of these fail on the starting code too, most of them because they expect Linux. The tenth was a new test that expected the answer of Linux for an image. It is corrected in `ccce297f9`, and passes there.

### What was not run or shown

- No VM moved between two physical machines, which two of the cases for pairs of `kvm-x86_64` need.
- On Linux, 34 of the 108 cases for `kvm-x86_64` did not run. 31 of them need guests, such as those of consoles, of the agent, of its installation at the first boot, of nesting and of `cpu.weight`. The other three check a refusal, which needs a host that lacks the capability.
- Five NixOS tests for `tcg-x86_64` did not run (`anywhere`, `appliance-fleet`, `reach`, `stop-times` and `system-mode`), nor did 16 of the 25 cases for `any`, among them the tests of the appliance, of the guest packages and of the image worker.
- On the Mac, 37 other cases with guests did not run, nor did 6 of `roost-vmm-proxy`, nor the tests of `roost-archive` and `roost-backup` that need launchd.
- The check for retired features had only run by hand and not in CI when this was written.
- The [generated reference](feature-index.md) shows even features with zero tests. CI flags a lost last claim per target and condition. A change in what a backend offers still depends on the backend tests.

### Follow-ups

- **A field of a VM is the longest path that is left,** with about 20 files by hand.
- **Services name their operation as text,** in about 90 calls such as `permit.require("vm.unlock")`. The declared operation has the same name.
- **macOS CI** runs the CLI, client, convergence, launchd, host backend, telemetry and proxy checks. Guest tests still require the Apple silicon lab.
- **`--unlabel` does nothing** on `access token create`, `access device create` and `grant create`, as before the migration.
- **`?release=true` checks the stored spec again** for images, volumes, pools, nodes, relays and the settings of nodes, as before. If a rule gets stricter, such an object can't be handed back until its spec is corrected.
- **`vm.restore` answers 500 to an administrator** if the backup doesn't exist, as before. It should be 404.
