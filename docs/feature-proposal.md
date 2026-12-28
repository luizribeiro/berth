# How Roost actions become features

**Design for implementation.** [Today's code](features.md) and the [migration plan](feature-plan.md) are separate. Rust snippets show the intended authoring experience. The syntax is illustrative.

A developer adding a snapshot action should open the snapshot module, describe the request and reply, implement the action and write its tests. The API reference, permission table and feature index should follow from that work. A new backend supporting the same behavior should change its offer and run the shared scenario without editing the action.

## The unit of work

A **resource** is something a person manages. An **action** is an operation on it. A **feature** is a behavior someone can observe and test. A **capability** is something a backend or storage pool can provide. A **privilege** is a right a caller needs on an object. Roles group privileges. Access control list (ACL) entries assign roles to subjects at particular paths.

For example, a user asks to restore the snapshot `before-upgrade` on VM `web`. That is one action and one feature, `vm.snapshot.restore`. A pool needs the `storage.snapshot` capability. The caller needs `storage.use` on that pool. A machine can offer snapshots while this particular user is forbidden to restore one. None of those facts proves a restore test passed.

**Make the action the shared contract. Generate the catalogue by reading the product.** Product crates never import the reporting tools. The portable API contract connects the client to the daemon. The implementation stays with the code that can run it.

| Fact | Owner | Readers |
| --- | --- | --- |
| Resource name, action ID, route, input and reply types, dispatch, access and manifest behavior | Portable API module | Typed client, daemon, guest filter, OpenAPI, convergence and catalogue |
| CLI spelling, conflicts, prompts, formatting and multi-call workflows | Local Clap command and its implementation | CLI, help, completions, CLI inventory |
| What a field means | Its request, configuration or argument declaration | Validation, catalogue and reference |
| Which objects a request touches | The action's server code, using local state | Existing authorization engine and audit path |
| ACL evaluation, roles, delegation and grant limits | `roost-auth` and the fleet's policy | Each node making a decision |
| Backend needs, offers and storage capabilities | Spec, backend and storage owners | Placement, admission, conformance and catalogue |
| What a test checks, and what happened | Test or scenario, then the runner | Feature index and execution reports respectively |

## Where to look

Use the same family names across the existing crate boundaries. This is the proposed snapshot layout. Keep small families in a single file per layer.

```text
crates/
  portable/api/src/resources/vm/snapshot.rs   requests, replies and actions
  bin/roost/src/vm/snapshot.rs                CLI options, confirmation and execution
  bin/roostd/src/api/vm/snapshot.rs           typed bindings, resolution and handler
  daemon/node/src/snapshots.rs                locked state changes and storage checks
  tests/e2e/tests/snapshots.rs                user-visible behavior
  tests/e2e/tests/macos/snapshot.rs           Apple-specific assertions
```

Keep a type used by one action beside it. Move a shared type only to its nearest common owner. Keep service traits in `roost-service` and reusable VM logic in the node. No file per field, pass-through service or duplicate cross-crate model. A long command match should delegate to the local command module, where the arguments and run function are readable together.

A single `impl Vm` containing portable definitions, Clap options and daemon methods would couple the client to server code. Rust also disallows inherent implementations of a foreign type. Preserve [the dependency boundaries](../xtask/layers.toml) and Wasm builds. A reader should be able to follow a typed Rust name across that boundary with “go to definition”.

## Describe an operation once

Keep [typed operations](../crates/portable/api/src/op.rs) and the small existing [declaration macro](../crates/portable/api/src/ops.rs#L21-L55). Move the declarations out of the central list into the owning resource modules. Write the common facts once per family. Put exceptional facts on the action that needs them.

```rust
ops! {
    target: Vm, runs_on: Host, guests: Never,

    /// Restore the disks and EFI variables of a stopped VM from a local snapshot
    VM_SNAPSHOT_RESTORE: "vm.snapshot.restore" Post "/v1/vms/{vm}/snapshots/restore"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation {
            success: 202,
            version: Required,
            manifest: Transient(SnapshotChange),
            requires: BackupRestore,
            uses: [
                OnTarget(VmConfigure), OnTarget(VmPower), OnTarget(VmCredentials),
                EachSnapshotPool(StorageUse),
            ],
        }
}
```

- `runs_on` selects the receiving node, fleet home, resource host, placement result or fanout. The host owns this VM. A paired test target describes which machines a test used.
- `guests` controls what a workload identity may call. `Never` excludes guests, `SelfOnly` limits them to themselves, and `Granted` applies delegated rights. Whether the VM is stopped is a separate runtime condition.
- `requires` names the primary privilege on the target. `uses` lists the additional checks in decision order. `OnTarget` always checks the VM itself here. `EachSnapshotPool` checks each pool the VM needs. Each family must specify its target, execution scope and guest exposure. Resolve family values and any action override into each row and print them there in the review page. No implicit public endpoint or privileged caller. Model public, principal, node, local administrator, authority and invitation entry paths explicitly. Keep special exceptions such as a node vouching for a guest lease visible.
- `version` describes support for `If-Match`. Distinguish unsupported, optional and required. Respect the current point of enforcement so an unauthorized caller cannot learn an object's version. `manifest` explains whether the write corresponds to desired state. Reapplying a manifest must never restore a snapshot.
- Preserve the stable operation ID, method, wire path, status and summary exactly during migration. Derive payload shape, path parameters and object visibility from the existing types. A write returning an object requires the appropriate read privilege. Bind this to the resource's declared read action, removing the [order-dependent search](../crates/portable/api/src/op.rs#L106-L115).

The typed constant tells Rust which path, query, request and reply an action accepts. The macro emits that constant and its module's slice of descriptors in the same expansion. Have the module declaration list compose its child slices into `OPS: &[&OpSpec]` at compile time. Preserve existing `ops::VM_SNAPSHOT_RESTORE` imports through generated re-exports. Make the composition the only declaration of those modules. Test the assembled IDs against the independent handler set. No global list of individual actions, linker registration, scanning a source tree at server startup or generating a second SDK. Check IDs, route shapes, overlaps and registration uniqueness before a map can overwrite an entry.

On the daemon side the binding belongs with the handler.

```rust
fn add(routes: &mut Routes) {
    routes.add(&ops::VM_SNAPSHOT_RESTORE, change);
}
```

[The existing router](../crates/bin/roostd/src/api/routes.rs) type-checks the function against the path, query, request and reply. Keep one handler for related snapshot mutations. Keep raw handlers for transfers, upgrades and event streams. Check their payload modes explicitly. Keep Hyper, the existing signed client and its upload, watch, stream, placement, redirect and retry logic. Generating ordinary typed calls is already the job of `Op` and `Client::call`.

### Remove the repeated collection definitions

[Fourteen collections](../crates/portable/api/src/ops.rs#L932-L947) already bind four separately declared actions each. For uniform collections extend that declaration to emit the four operations, the existing `Collection` implementation, typed lookup by kind and verb, and the association with the manifest field. For example, the user resource would supply these facts once.

```rust
collection! {
    User(UserSpec, NamePath, NoQuery, PutRequest),
    id: "user", path: "/v1/access/users", manifest: users,
    target: Access, guests: Never,
    read:  (AccessRead, Local),
    write: (AccessModify, Home),
}
```

Keep the present per-operation summaries. Expand only genuine conventions. Start with User, Group and Role. Keep explicit operations in the same local `ops!` form for families that differ, referencing them from the collection in that module. Stop adding options to the shorthand when four plain rows are easier to read. A node's deletion, key binding, image import or grant update needs its own explicit differences. Reuse the generic CLI and daemon collection handlers. Remove string splitting in [policy lookup](../crates/daemon/service/src/access.rs#L43-L66) and derive the inputs of [the Nix coverage checks](../xtask/src/declared.rs) from the declarations. Still compare against the actual manifest schema. Manifest eligibility, matching a signed declaration and resolving the authoritative node are distinct decisions.

## Keep permissions local and decisions independent

Two questions need different answers. A reader of the reference wants to know what a move *could* require. A node handling a request must know exactly which objects *this* move touches. [Today](../crates/portable/api/src/ops.rs#L120-L129) a flat list describes possible privileges. The [handler](../crates/bin/roostd/src/api/move_auth.rs#L46-L107) rebuilds that list with real targets and conditions.

Keep a single ordered sequence of rules with the action. Simple rules always check the target. A repeated rule expands to one check per object. Conditional rules get their objects from the Rust function that understands the request. The daemon resolves these into the existing `(Privilege, Target)` pairs. The reference lists the same rules, their conditions and where they run.

| For a valid `vm.move` request | Check | Where |
| --- | --- | --- |
| Always, including cancellation | `vm.configure` and `vm.power` | Source VM |
| Moving, including preview | `vm.create` and `node.target` | New VM in its project on the destination, and destination node respectively |
| Switching backend | `vm.credentials` | Source VM |
| Moving | `storage.use` | Each distinct destination disk pool |
| Moving with interfaces | `network.use` | Destination project network |
| Moving with unrestricted reach or a non-loopback forward | `network.expose` | Destination project network |
| Moving a nested VM | `vm.nest` | New VM on the destination |

For moves, the handler supplies `switching: request.switch_backend.is_some()`. Its rule supplies the condition description, `VmCredentials` and the source VM target. A valid cancellation ends after the source checks. Validate before resolving conditional rules. A failed lookup must never become an empty success. Preserve valid empty sets such as a VM with no interfaces.

**Close the final permit interface.** Simple actions only pass their target. For dynamic actions, let the declaration define the typed inputs for its rules. Share an input type for identical rules. For example, snapshot restore takes the VM and the resolved pools. The handler cannot add an arbitrary privilege or skip a required argument. Only the authorization adapter expands these facts into pairs. Bind the resolver to the action in typed Rust before route registration erases the types. Check the actual operation identity on shared handlers and sub-operations. Keep `Op`, `Permit` and the public client independent of the resolver.

Put the shared conversion to an authorization request in `roost-service`. The daemon owns HTTP handling and audit. [Fleet admission](../crates/daemon/fleet/src/answers.rs#L221-L271) must use the same `vm.create` rules on the receiving node, with its own placement facts, lease and manager. [Fleet visibility](../crates/daemon/fleet/src/answers.rs#L448-L464) uses the `vm.get` rule. Neither passes through the HTTP handler. [Guest reach](../crates/daemon/workload/src/guests.rs#L138-L179) uses the `vm.get` identity to ask about each granted privilege on a hypothetical child. Keep this as a named policy query returning a decision only. Substituting a fixed `vm.read` there would change which privileges are reported. Check production callers of `authorize` in `just deps` so new direct decisions get reviewed.

Replace the [open-ended list](../crates/bin/roostd/src/api/call.rs#L76-L100) on that path. For calculated spec needs, use a closed enum of uses with their targets in the original sequence. Derive the possible privileges from its variants. Map or filter them exhaustively for each action and retain the separate grant demand. A generic escape accepting raw pairs here would undo the guarantee. Types cannot prove a condition is true or a pool list complete. Test both independently.

Preserve [the order of checks](../crates/portable/auth/src/authorize.rs#L451-L465) because the index of the first denial is observable. For clone and restore beside an existing VM, resolve spec needs, then source rights, then `vm.create` on the new VM. Expand rules at the final permit decision for the operation actually being authorized, including sub-operations. Keep preliminary `screen` calls and list filtering separate. Count the implicit object read as a declared check. [The permit](../crates/bin/roostd/src/api/call.rs#L319-L327) appends that read, while [OpenAPI](../crates/portable/api/src/openapi.rs#L93-L98) publishes it first. Preserve the published order of `x-roost-uses`. Where it differs, project the same rules in that order, for example `vm.credentials` first for `vm.move`. Keep any ordering override local and check it against the published schema.

Check declared rules against actual decisions in tests. Capture exact targets, order and omissions with independent scenarios. Preserve every existing runtime check. Do not introduce a new runtime refusal based on incomplete public metadata. Reconcile mismatches before enforcing completeness for each migrated family. Any change to public metadata or product policy needs separate review.

- [Changing expiry](../crates/daemon/service/src/settings.rs#L208-L221) can require `vm.delete` for `vm.put` and `vm.patch` when adding or shortening delete-on-expiry. [The handler](../crates/bin/roostd/src/api/vms.rs#L236-L248) checks it. [The current list](../crates/portable/api/src/ops.rs#L96-L106) omits it. Cover earlier, unchanged and later deadlines.
- [Backup restore](../crates/bin/roostd/src/api/backups.rs#L168-L201) starts from create needs. [Clone](../crates/bin/roostd/src/api/vms.rs#L423-L436) filters image, volume and node checks. Both publish the same list. Verify reachable differences with valid fixtures. Share only identical calculations from [service needs](../crates/daemon/service/src/needs.rs).
- Mark a rule checked inside the service with its named owner. For `grant.put`, the [handler](../crates/bin/roostd/src/api/access.rs#L313-L335) obtains a permit while [grant validation](../crates/portable/auth/src/handout.rs#L713-L748) checks `grant.bind` and what the writer may delegate. Test that rule there, including the escalation denial. Keep it out of the permit's list of additional checks.

Preserve the [audited permission decision](../crates/bin/roostd/src/api/call.rs#L300-L359) and [service verification of the permit](../crates/portable/auth/src/authorize.rs#L195-L226). The service independently knows the operation and actual objects it is changing. It must still refuse a permit for another operation or pool. A snapshot includes the default pool for UEFI variables where relevant. Deletion must remain possible after loss of snapshot support. The [node implementation](../crates/daemon/node/src/snapshots.rs#L68-L165) owns the lock, version, state and actual pool checks.

Keep request-dependent algorithms such as spec differences, delegation, resource ceilings and list filtering in their existing owners. Document their named checks and feed their concrete requirements to authorization. Expose what is conditional in the reference. Never pretend a list of possible privileges is a complete executable policy. Preserve per-object visibility, redaction, alternate targets, manager protection, special caller rules and denial auditing. Use cross-crate tests to tie the [authorization exceptions](../crates/portable/auth/src/authorize.rs#L252-L256), system tasks and manager exceptions to the operation inventory without an API dependency in `roost-auth`. Keep the original signed evidence on moves. [Each node](../crates/bin/roostd/src/api/move_auth.rs#L274-L295) resolves and authorizes against its own state. A preview still has to pass authorization.

Keep [role definitions and grant rules](../crates/portable/auth/src/privilege.rs) in `roost-auth`. Derive the role table from the rules that compute memberships. Preserve inherited roles, guest-only and node-only exclusions, per-path ACLs and [restrictions on delegating rights](../crates/portable/auth/src/handout.rs). Group each privilege's stable spelling, built-in role memberships, guest grantability, manager and limit classifications in its existing declaration. Expand to the existing enum and predicates. Make each membership decision explicit, including membership in no role. Keep operation-specific exceptions local to their owner and verify memberships against independent role expectations. No per-route copy of the role matrix and no reverse dependency from authorization to the API.

## Keep the command with the workflow

A CLI command can orchestrate several requests. For example, [snapshot restore](../crates/bin/roost/src/vm/snapshot.rs) asks for confirmation, lists snapshots, pins the VM ID and resource version, sends the restore, verifies the reply and optionally waits. Only the CLI needs `--yes` and `--no-wait`. Only the HTTP request needs the version header. The typed action ties the two together. Calling list as a prerequisite does not make a restore test a list test.

Keep Clap as the authority for actual syntax. Reuse direct argument shapes where they really match and bind a command to a typed operation where they differ. Preserve local paths for output, interactive prompts, offline commands and translations such as `--backend` plus `--reset-efi` becoming nested `switchBackend`. Sharing a declaration must never expose a new flag, pull Clap into portable crates or silently change defaults. Keep the existing [global option precedence](../crates/bin/roost/src/main.rs#L151-L182).

## Discover inputs automatically, name independent behaviors locally

Today [the catalogue](../xtask/src/features/mod.rs#L135-L218) joins exact names and supplies a list of exceptions. A future contributor should never have to edit that list. There are three different identities.

| Identity | Example | Lifetime |
| --- | --- | --- |
| Operation ID | `vm.move` | Stable across client, server, audit and signed calls |
| Interface location | `roost vm move --dry-run` or `MoveVm.dryRun` | Actual spelling from Clap or the wire schema |
| Feature key | `vm.move.preflight` | Stable lookup for documentation, tests and reports |

Every public action and runnable command enters the inventory even with zero tests. Keep internal actions in routing and authorization checks, with their visibility explicit. Never publish internal actions simply because a handler exists. Keep actual command names as search terms. For example, connect `vm.show` to `vm.get` as a CLI binding while preserving historical keys. A command may orchestrate several actions, and one action may have several clients. A binding describes which operation a command invokes. It makes no claim of behavioral equivalence. Keep exact evidence claims. A REST test never proves CLI formatting.

### Link the interfaces without a second command registry

Extend [the Clap inventory test](../crates/bin/roost/src/main.rs#L238-L268) to write actual command paths, argument IDs, spellings, choices and bindings. Use the existing command tree for discovery, including commands without tests. Use the same collection constants as the CLI for standard list/show/set/delete bindings. For custom commands keep a small local binding beside the command module. Reference typed operations and name only the translations the ordinary case cannot express.

```rust
let bindings = [
    bind("show", &ops::VM_GET),
    bind("move", &ops::VM_MOVE)
        .field("backend", "switchBackend.to")
        .field("reset_efi", "switchBackend.resetEfi"),
];
```

Resolve local names relative to the actual parent command. The inventory test takes the common descriptor from each typed constant, so the table can hold different request types. Reuse the same typed constant in execution. Keep the table out of production. Every path needs an explicit disposition through a collection, a direct operation, a workflow or a local command. Map an operation to zero or more commands. Record the main action and any prerequisites separately for workflows. An offline command has no HTTP dependency. Reject missing, duplicate or dangling bindings and unrecognized wire paths. Keep [independent CLI expectations](../crates/bin/roost/tests/cli/commands.rs#L166-L216). Use observed calls as a cross-check, never as the only source of bindings or the expected answer.

Audit the 43 currently matching names individually. For example, [`backup open`](../crates/bin/roost/src/backup/directory.rs#L79-L109) can inspect a directory locally or work with a fleet. [`backup.open`](../crates/portable/api/src/ops.rs#L690-L693) is one remote step. Keep the operation ID. Give local inspection its own feature and review all six current `backup.open` claims against their assertions. Keep the old command searchable. If historical results cannot distinguish the cases, report them as legacy or stale. Never credit both.

### Before and after adding a move preview

Today the contributor edits [Clap](../crates/bin/roost/src/vm/mod.rs#L119-L140), [the request](../crates/portable/api/src/resources/vm.rs#L322-L334), [the move implementation](../crates/bin/roostd/src/api/moving.rs#L329-L353) and a string array in `xtask`. Keep the real API and CLI work. Move the *meaning* of the option onto the declaration. In this example the whole new behavior has one key.

```diff
 pub struct MoveVm {
     pub to: NodeRef,
+    /// Check the move without reserving resources.
+    #[doc(alias = "vm.move.preflight")]
+    #[serde(default)]
+    pub dry_run: bool,
     // …
 }
```

```diff
     #[arg(long)]
     to: NodeRef,
+    #[arg(long, conflicts_with = "cancel")]
+    dry_run: bool,
```

The first field is JSON. The second is an actual CLI option with a Clap-specific conflict. Bind the command to `VM_MOVE` once. Project simple fields within that binding by their Rust argument ID and the request's naming convention, only for unique matches. Here the actual Clap ID `dry_run` joins the body property `dryRun`. Validate against the real path, query and body schemas. Resolve ambiguity explicitly. Preserve the existing help text, omitted here. Account for presentation-only switches locally. Never derive identity by matching similar words across the workspace. The CLI inventory is generated.

The command builds `MoveVm { to, dry_run, … }`. Implement the preview in the same handler and preserve its validation, early return and absence of reservations. Link the [existing round trip](../crates/tests/e2e/tests/moving.rs#L148) to the outcomes it actually asserts. Preflight needs no additional backend capability. Keep the path and method unchanged.

### How a feature is discovered

Reserve dotted lowercase Rust documentation aliases in participating modules for feature keys. The alias is searchable with rustdoc and has no effect on serialization or the public schema. Extend the existing `syn` walk to read literal aliases, their containing item, documentation and file path. Use the containing type and field as the source anchor. Match them to a unique reachable schema type and property using the normal naming rule. For renamed, flattened or generic cases use a checked local binding to the emitted schema identity. Never implement another Serde or Clap parser. A missed or ambiguous match is a diagnostic at the declaration.

Keep aliases on concrete items. Macros such as `caps!` and `ops!` already emit their own inventories. For other generated items make the producing macro expose its metadata, since a source scan cannot see expanded code. Ignore ordinary rustdoc aliases outside the reserved convention. Check the toolchain's attribute restrictions, Clap help and rustdoc with the first field and variant before adopting this spelling. If an item cannot carry an alias, put its key on the nearest owning type or function. No side file.

Scan platform-gated sources even on hosts where they do not compile. Label those references as source declarations. Validate host-specific CLI output on the matching platform, preserving other platforms' inventories when updating. Use the actual view and guest action enumerations to detect missing entries. Use a local Nix declaration or a structured header for a Nix-only behavior. Keep test claims separate from definitions.

### Review what changed

Enumerate real inputs independently of feature annotations. Walk the built command tree and published schema shapes, including path, query, headers, bodies, nested references, optional fields, flattened groups, shared types, map values and enum choices. Follow references with cycle detection. Count a global option once at its declaring command. Preserve all reachable uses of a shared type. Track inputs by operation and location so two `name` fields cannot shadow each other.

Generate a compact, sorted `docs/feature-index.json` containing the public keys and input locations alongside the Markdown. CI verifies regeneration and separately compares that file with its base revision. Read the base as data without building it. The hermetic Nix check only needs declared sources and committed outputs.

Regeneration alone cannot approve a removal. For an intentional retirement, name each removed identity in a `Retires-Feature` or `Retires-Input` Git trailer and explain replacements and the handling of old claims in the commit. Match trailers introduced in the compared range to the exact removals. Preserve them when squashing. Reject both missing and stale entries. This keeps the exception with the reviewed change.

An ordinary value like `--to` appears under its parent automatically. Give a separate key to a behavior with a distinct promise, permission, support condition or test, such as cancellation. Multiple fields can contribute to one behavior, for example `ttlSeconds` and `onExpire` to `vm.expiration`. Track new fields and choices in a generated, reviewed diff even when they have no separate key. Never infer evidence for an option from the parent action. The check can catch a missing input and a dangling marker. It cannot tell whether a new branch behind an existing input is a new user promise. Make that question part of change review.

## Reuse the existing backend and test architecture

- Keep [capability definitions](../crates/portable/caps/src/catalogue.rs), [exhaustive spec requirements](../crates/portable/spec/src/needs.rs) and storage offers with their owners. Preserve the distinction between kinds of disk operation, VM features, host conditions and acceleration. An authorization failure says nothing about hardware support.
- Have conformance and daemon registration refer to the existing backend identities. Check that each runnable backend and reference configuration has a corresponding probe, implementation and scenario selection, or an explicit reason it is unavailable. Keep platform dispatch in the platform layer. Show backend, accelerator and architecture independently. For example, QEMU with KVM and QEMU with HVF are different targets. Keep TCG identified as emulation with no invented Roost offer.
- Keep [scenario declarations and test claims](testing.md#linking-a-test) beside their assertions. `shows` names a successful behavior. `refuses` names a rejection the test verifies. Prerequisites such as an available console never count as evidence of the behavior being tested. Keep multiple tests per key and target and multiple claims per test.
- Remove the fixed list of non-E2E test files in [the scanner](../xtask/src/features/scan.rs). Find claims wherever tests live, including ordinary tests that opt in, platform-only modules and Nix tests. Keep the existing ignore grammar for slow cases, use the same claim clauses in a test doc line for opt-in ordinary tests and in a header of each Nix test. Reconcile all Nix filenames before retiring the TOML map. Resolve package, binary, module, variant and condition before enabling execution. Check selectors against compiled test lists on each applicable platform. An ignored helper process is not a scenario. Never execute it just because it has an ignore attribute.
- Keep [the existing runner](../xtask/src/features/run.rs) and [report semantics](testing.md#running-tests-and-saving-evidence). Preserve ordering for host pairs, partial results, stale evidence detection, test names and conditional skips. A change in claims or identity must not silently transfer a previous result. An unrun case is still a gap in execution evidence.

## One catalogue, several views

`just features` and its JSON mode stay the entry points. Extend the existing catalogue with interface locations, source links, conditions and the effective operation metadata. Generate Markdown from that same data during `just matrix`. Keep this work out of ordinary builds. Provide a short GitHub index at `docs/feature-index.md` with links to family pages and a complete permissions view for route review. Link stable file paths and Rust item names. Keep output deterministic and split large tables at family boundaries.

A proposed entry, with one existing test link shown, would read like this.

> **`vm.move.preflight`** · Check what would block a move without reserving resources.
>
> `roost vm move --dry-run` · `MoveVm.dryRun` · [Move handler](../crates/bin/roostd/src/api/moving.rs)
>
> | Configuration | Linked checks | Execution |
> | --- | --- | --- |
> | `fake-x86_64>fake-x86_64` | [Round trip and blocked preview](../crates/tests/e2e/tests/moving.rs#L148) | Simulation. See the selected run report for results. |

Render **No linked tests** even for a feature that has never been exercised. Keep offers, success checks, refusal checks and unmet coverage separate. Put volatile observations in the selected report. A source-only page cannot say that a test passed. The read-only catalogue command should need neither a fleet nor a guest. JSON remains sufficient for an agent to query the data with SQLite.

Use a separate, reviewed authorization expectation table for representative roles, actors, targets and conditions. Compare actual decisions with those expectations, including wrong-project, wrong-pool and missing-privilege cases. Check new resource kinds and actions for test coverage or explicit, local exceptions. Fail if an exception becomes unnecessary. Keep the [route walk](../crates/bin/roostd/tests/route_walk/main.rs#L63-L107) and [service misuse tests](../crates/bin/roostd/tests/route_walk/permits.rs). The walk computes some expectations from the current declarations. Compare all migrated declarations with a frozen, reviewed baseline as well. Generating both expected and actual decisions from the same rule would make a missing check invisible.
