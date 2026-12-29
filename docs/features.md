# How Roost features get built

Start with the [feature index](feature-index.md) to find a command, the API operations it calls and the files that test each behavior. The page and `just features` read the same catalogue.

A **command** of `roost` or an **API operation** lets someone ask Roost for something. A **capability** is what a backend or a storage pool can provide. A **feature key** is the name under which `just features` connects a behavior to its tests.

Find your change below and follow its steps in order. The build and the tests ask for most of them. Read what nothing asks for before you call the change done.

- [A new option of an operation](#a-new-option-of-an-operation)
- [A new permission of an operation](#a-new-permission-of-an-operation)
- [A new field of a VM, or a setting](#a-new-field-of-a-vm-or-a-setting)
- [A new operation](#a-new-operation)
- [A new collection](#a-new-collection)
- [A new command](#a-new-command)
- [A new backend, accelerator or target](#a-new-backend-accelerator-or-target)
- [A new test](#a-new-test)

## The way of a request

`roost vm move web --to attic --dry-run` goes through three places.

1. [The command](../crates/bin/roost/src/vm/mod.rs) is the variant `Move` of an enum. Clap turns its fields into arguments and its comments into help. Its handler makes a `MoveVm` of them, and the client sends that.
2. [The declaration](../crates/portable/api/src/resources/vm/moving.rs) of the operation is beside the types of its request and its reply. The client, the daemon and the reference all read it.
3. [The handler](../crates/bin/roostd/src/api/vm/moving.rs) in the daemon [asks for every right at once](../crates/bin/roostd/src/api/vm/moving/auth.rs) and begins the work. Most handlers leave the work to [a service](../crates/daemon/service/src), such as `VmService`.

```rust
/// Move a stopped VM to another node
VM_MOVE: "vm.move" Post "/v1/vms/{vm}/move"
    (VmPath, ProjectQuery, MoveVm) -> MoveReply
    {
        requires: VmConfigure,
        uses: [
            OnTarget(VmPower),
            Every(MoveObject), Spec(ByMove),
        ],
        not_in_manifest: "An operation is not a state.",
    }
```

The comment is the summary in the reference. The types are those of the path, the query, the body and the reply. `requires` is the right that every request needs, and `uses` has the others.

## At the end of every change

1. Run `just schema`. It writes everything that is generated, such as the OpenAPI document, the options for NixOS, [commands.json](../crates/bin/roost/commands.json), [what each operation asks for](permissions.md) and [the index of features and inputs](feature-index.json).
2. Read the difference of the last two. They show the rights that you declared, and each new input. Nothing asks whether an input needs [a key of its own](#what-gets-a-key).
3. Give the behavior [a test that claims it](#a-new-test).
4. Run `just lint` and `just test`.

## A new option of an operation

`switch_backend` and `dry_run` are options of a move.

1. Add the field to the type of the request, here [`MoveVm`](../crates/portable/api/src/resources/vm/moving.rs). Make it an `Option` with `skip_serializing_if = "Option::is_none"`, like `switch_backend`.
2. The build stops wherever something makes such a request. Add an argument to [the command](../crates/bin/roost/src/vm/mod.rs) and pass it on there. The build says nothing about a type with a `Default`, such as `PatchVm`: look for those places yourself.
3. Refuse a wrong value in `validate!` beside the type, as [`RelaySpec`](../crates/portable/api/src/resources/relay.rs) does, or in the handler once the caller may see the object, as [a move](../crates/bin/roostd/src/api/vm/moving/auth.rs) does.
4. Implement it. If the build stops in the handler with "pattern does not mention field", say there whether the option names an object. If it takes a right that the operation doesn't ask for yet, go on with [the next section](#a-new-permission-of-an-operation).

Nothing asks for the rest.

- **Effect.** All tests pass while the daemon ignores the option. Write the one that fails.
- **Older daemons.** They refuse a field that they don't know, and a Boolean with a plain `#[serde(default)]` is in every request. That is fine only for a field that comes together with its operation, like `dry_run`.

## A new permission of an operation

Add it to `uses`, in the order in which the rights are checked. Whoever is refused hears about the first that is missing.

| The right is about | Rule |
| --- | --- |
| The target of the operation, in every request | `OnTarget(VmPower)` |
| Another object, or the target in some requests only | `On(RenameObject::Project)`, or `Every(MoveObject)` for a whole family |
| What the spec of a VM names | `Spec(ByMove)`, see `Named` in [rule.rs](../crates/portable/api/src/rule.rs) |
| What only the handler or the service can find out | `Outside(BackupRestore on "the backup")`, or `Outside(Handout)` for a write that can give somebody a right. |

An object is a line in a family beside the declaration.

```rust
object_family! {
    MoveObject {
        /// the VM, when it switches its backend
        Itself Switched: [VmCredentials],
    }
}
```

`Itself` is the target or nothing, `One` is exactly one object, and `Any` is any number of them. The comment goes on after "`vm.credentials` on" in [what each operation asks for](permissions.md). In [`facts`](../crates/bin/roostd/src/api/vm/moving/auth.rs) the handler says when a request touches the object, and the build asks for that line.

```rust
MoveObject::Switched => when(request.switch_backend.is_some(), source),
```

For the first object of an operation, its handler also has to call `permit_with(target, &facts)` in place of `permit(target)`, or of `permit_found()` with `call.found()?` as the target. Until then every request fails with "nobody said what vm.unlock touches".

A right that Roost doesn't have yet is a line in `privileges!` in [privilege.rs](../crates/portable/auth/src/privilege.rs), with the roles that hold it, and one in the table of its tests. `just bless` records how policies write it, see [ADR 55](adr/0055-what-may-grow.md).

Nothing asks for the rest.

- **A test that somebody is refused**, for every rule but `Outside`. The tests that go over all operations follow a wrong declaration. Show the order of the rights in [order.rs](../crates/bin/roostd/tests/route_walk/order.rs), and beside `facts` when an object counts.
- **A rule that a handler has besides**, such as that only people, tokens and root can move a VM. Add it to `HEAD` in [permissions.rs](../xtask/src/permissions.rs), the part of [what each operation asks for](permissions.md) that is written by hand.
- **A question of your own.** `call.has(..)` ignores who manages the object and leaves no audit record. Use it for a hint or for what an answer leaves out, never to decide whether somebody may do something. A handler that still has to refuse by it uses `call.deny`, which leaves that record.

## A new field of a VM, or a setting

`cpu.nested` takes a capability and a right. A field like it changes about 20 files, without the generated ones.

1. Add it to its type in [vm.rs](../crates/portable/spec/src/vm.rs), as an `Option` with `skip_serializing_if`. "Pattern does not mention field" then stops the build wherever somebody has to decide about it, and the comment there says what: whether a backend has to know the field, or whether a change waits for a restart. If there is nothing to do, write `field: _`, but never `..`.
2. A default also needs a line in `each_field` in [resolve.rs](../crates/portable/spec/src/resolve.rs). The field then "is missing in a complete spec" of every stored VM, so a node can't read the VMs that it has. [ADR 55](adr/0055-what-may-grow.md) says when that is fine.
3. If a backend has to know the field, add it to [`ResolvedVmSpec`](../crates/portable/spec/src/resolved.rs), and another value of it to the list in `variations` in [props.rs](../crates/portable/lower/src/props.rs). A test then says "makes the same VM whatever these fields say" until each backend that offers the capability uses it. The build is content with `_` there, and then no test notices a backend that ignores the field.
4. If it takes a right, add a line to `SpecUse` in [rule.rs](../crates/portable/api/src/rule.rs) for new VMs, copies and moves, and one to `ChangeObject` in [vm/change.rs](../crates/portable/api/src/resources/vm/change.rs) for a VM that exists. The build and the tests lead from there to the handlers.
5. Add an argument to [vm/spec.rs](../crates/bin/roost/src/vm/spec.rs), pass it on in `patch` in [vm/set.rs](../crates/bin/roost/src/vm/set.rs) too, and show it in [`roost vm show`](../crates/bin/roost/src/vm/mod.rs).

A setting asks for less.

| Setting | Type | What the build and the tests ask for |
| --- | --- | --- |
| Default or limit for VMs | `VmDefaults` or `VmLimits` in [settings.rs](../crates/portable/types/src/settings.rs) | Its checks, and that `roost settings show` has it. Give a new limit its schema bounds and [Nix description](../nix/module/settings.nix). |
| Of a node | `NodeSettings` in [node.rs](../crates/portable/api/src/resources/node.rs) | Its `Default` |
| Of the fleet | `FleetSettings` in [policy.rs](../crates/portable/auth/src/policy.rs) | Its checks, and a sample in [vectors.rs](../crates/portable/auth/src/vectors.rs) |
| In `node.toml` | `NodeConfig` in [config.rs](../crates/daemon/service/src/config.rs) | The parity check compares the generated configuration schema with [the NixOS options](../nix/module/settings.nix). Decide separately what the API may expose in `view`. |

Nothing asks for the rest.

- **The right.** [`SpecTargets::of`](../crates/daemon/service/src/needs.rs) stops for a field of the spec itself, a disk, an interface or the placement, until you say whether it names an object. It doesn't stop for one in a group such as `cpu`. A handler that never asks for the right in a change passes, too. Write tests like [nesting.rs](../crates/bin/roostd/tests/route_walk/nesting.rs).
- **The command.** For CPU and memory options, update `ComputeOptions::add_to` in [spec.rs](../crates/bin/roost/src/vm/spec.rs). Check file precedence and explicit values in both `vm create` and `vm set`. An option for a setting goes into [settings.rs](../crates/bin/roost/src/settings.rs) or [node.rs](../crates/bin/roost/src/node.rs).
- **What the guest sees**, in [`GuestAbi`](../crates/portable/spec/src/abi.rs). Nothing else notices when a VM starts on other hardware than before.
- **Wrong values**, in [validate.rs](../crates/portable/spec/src/validate.rs) for a VM, and beside the type for a setting.
- **Effect** of a setting. All tests pass while the daemon ignores it.

## A new operation

`vm.rename` is a small one to copy.

1. Add a row to `ops!` beside the types, here in [vm/change.rs](../crates/portable/api/src/resources/vm/change.rs). The head of `ops!` says what holds for all its rows, and a row can differ. If the build says "no rules expected" about the ID, the `///` summary is missing. About a field, it means that `requires` doesn't come first.
2. Put each new type of a body or a reply in `json_payload!`. For writes that require a current version, use `version: (Required, NO_VERSION)` with a message beside the declaration, as in [snapshot.rs](../crates/portable/api/src/resources/vm/snapshot.rs). This sets the OpenAPI requirement and the check after the permit.
3. Register a handler in [the daemon](../crates/bin/roostd/src/api/vm/change.rs) with `routes.add`, which checks the body first. [Its variants](../crates/bin/roostd/src/api/routes.rs) are for streams, for a write that can release the object, and for a handler that has to check the caller before the body.
4. Add what it does to the trait of [the service](../crates/daemon/service/src/vm.rs), to [its implementation](../crates/daemon/node/src/vms.rs) and to the [fakes](../crates/bin/roostd/tests/route_walk/fakes.rs).
5. Add an example of the body to `body` in [world.rs](../crates/bin/roostd/tests/route_walk/world.rs). The tests there say "EOF while parsing a value" without it.
6. Say in `NEEDED` in [op_table.rs](../crates/portable/api/tests/op_table.rs) which right it takes. The other tests follow a wrong `requires`.
7. Add [a command](#a-new-command). If it has none, or needs more than a line in `commands` to run, say so in `NOT_IN_COMMANDS` in [commands.rs](../crates/bin/roost/tests/cli/commands.rs).

Nothing asks for the rest.

- **The permit.** The service begins with a line like `permit.require("vm.unlock")?`, so that no handler can come with the permit of another operation. Add the call to [permits.rs](../crates/bin/roostd/tests/route_walk/permits.rs), which then does ask.
- **A full disk.** An operation that makes room belongs in `MAKE_ROOM` in [audit.rs](../crates/daemon/access/src/audit.rs). No change begins before its audit record is on disk, and only these may use the reserve for it.

## A new collection

A collection is a kind of object that people list, show, write and delete, and that a manifest can declare. [relay.rs](../crates/portable/api/src/resources/relay.rs) says in one short file all that the API knows about a relay.

1. Write such a file with the type, `collection!`, `validate!` and the spec. If one of the four operations is special, write rows in `ops!`, as [volume.rs](../crates/portable/api/src/resources/volume.rs) does. A handwritten DELETE uses `removes: Volume` for a volume. The PUT names the manifest property. Add `enrolled: true` for objects that join or log in, such as devices and nodes. Pruning then releases management without deleting the object.
2. In [resources/mod.rs](../crates/portable/api/src/resources/mod.rs) add `mod`, `pub use`, a variant of `Kind` and the name in `families!`. Until then the file isn't compiled, and nothing says so.
3. Add the field to `Manifest` in [manifest.rs](../crates/portable/api/src/manifest.rs), and an example to [everything.json](../crates/portable/api/tests/everything.json), which the tests of the API, the converger and roostd share. `ManifestEntry` is only for a kind without a project and without data. Any other needs a type of its own, like `VolumeEntry`, and its `Entry` says where the project is and what happens to the data. Add a kind without data to the list of them in [collections.rs](../crates/portable/api/tests/collections.rs). Only volumes may have data so far, because the ledger of the converger knows no other.
4. Let the converger apply it. It needs a line in `declarable!` in [kinds.rs](../crates/platform/converge/src/kinds.rs), and `apply` and `prune` in [run.rs](../crates/platform/converge/src/run.rs). A kind in a project also needs `is_left_behind` in `declarable!`, as volumes have. Add the spec to `normal` in [node.rs](../crates/platform/converge/tests/apply/node.rs). Some of [its tests](../crates/platform/converge/tests/apply/main.rs) count all objects.
5. Write the four handlers as for [a new operation](#a-new-operation). Those of a relay are in [fleet.rs](../crates/bin/roostd/src/api/fleet.rs). Add an object to `fill_lists` in [world.rs](../crates/bin/roostd/tests/route_walk/world.rs), so that the list has something to show.
6. Say who manages an object, in `is_managed` in [api/manifest.rs](../crates/bin/roostd/src/api/manifest.rs). The arm for the access policy is only for a `PolicyKind`. With any other kind there, the converger can't remove its objects, and a test in [manifest.rs](../crates/bin/roostd/tests/route_walk/manifest.rs) says so.
7. Say who hears of a change, in `about` in [events.rs](../crates/bin/roostd/src/api/events.rs), unless the target is `Fleet` or `Access`.
8. Say who may read, write and delete an object, in `COLLECTED` in [op_table.rs](../crates/portable/api/tests/op_table.rs).
9. Add the commands. `objects::<Volume>("volume")` in [volume.rs](../crates/bin/roost/src/volume.rs) says for all four what they are for.

## A new command

1. Add a variant and what it does to the module of the command, such as [vm/mod.rs](../crates/bin/roost/src/vm/mod.rs).
2. A command that always performs the operation of the same name, like `roost vm unlock`, needs no binding. Otherwise list each outcome in the module's `bindings`. For instance, `roost vm create --dry-run` returns a placement plan, so the command binds both `vm.create` and `placement.plan`. Omit incidental lookups. Use `local` for commands that ask no node. Register a new module in [lib.rs](../crates/bin/roost/src/lib.rs).

   ```rust
   bind("vm.compatibility", &ops::VM_PATCH)
       .and(&ops::VM_MOVE)
       .note("only tries what a switch or a move would do"),
   ```

3. Run `just schema`, because the tests read what a command is for from [commands.json](../crates/bin/roost/commands.json).
4. Add a line that runs it to `commands` in [commands.rs](../crates/bin/roost/tests/cli/commands.rs), and what the fake node answers in [replies.rs](../crates/bin/roost/tests/cli/replies.rs).

Nothing asks for the line in `commands` if another command is already for the same operation. Then no test ever runs the new one.

## A new backend, accelerator or target

Follow [the steps](testing.md#adding-a-backend-accelerator-or-architecture) in the guide to tests, which also say what nothing asks for. A new capability is an entry of `caps!` in [catalogue.rs](../crates/portable/caps/src/catalogue.rs), and each backend says with it what it offers on a host.

## A new test

A test that shows a feature says so beside itself. An ignored test has the claim in its reason, and any other in its documentation.

```rust
/// shows roostop.overview on any
#[test]
fn fleet_charts_and_their_time_window_only_appear_on_overview() {
```

`shows` is for a behavior that works, and `refuses` for a request that has to fail. After `on` comes a target such as `kvm-x86_64`, or `any` if no backend matters. [Linking a test](testing.md#linking-a-test) has the rest. `just features --feature vm.move` lists the tests of a feature.

Ignored scenarios and NixOS tests need claims. Ordinary tests opt in. CI checks for loss of the last positive or refusal test of each feature when it compares [generated indexes](testing.md#retiring-a-feature-or-an-input). New features can start without tests. Use `just features --missing-tests` to find them.

## What gets a key

A command, an operation and a capability have their name as the key, like `vm.show`, `vm.get`, `lifecycle.pause` and `storage.snapshot`. An option, a field, a setting, an action of the agent or a page of `roostop` has none until you [put one on it](testing.md#naming-a-behavior), like `#[doc(alias = "vm.move.cancel")]`.

Do that if a test can show the outcome by itself. Trying a move and giving one up are such outcomes. `--to` only says where the VM goes. Two fields can share a key, as `ttl_seconds` and `on_expire` do with `vm.expiration`.
