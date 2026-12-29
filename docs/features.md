# How Roost features get built

Start with what a user can do. A **command** or **API operation** lets them ask for it. A **capability** describes something a backend or storage pool can provide. A **feature key** is the name `just features` uses to connect a behavior to its tests. One command can expose several behaviors, and many behaviors need no new backend capability.

For the proposed design, see [how actions become features](feature-proposal.md) and the [workspace migration plan](feature-plan.md). This guide describes the current implementation.

## Follow a move from the terminal to the daemon

Suppose you want to find out what would prevent moving the stopped VM `web` to node `attic`, without reserving resources.

```sh
roost vm move web --project demo --to attic --dry-run
```

### 1. Declare the command and its arguments

[The CLI entry point](../crates/bin/roost/src/main.rs#L43-L97) uses Clap, a Rust argument parser. [`#[derive(Subcommand)]`](../crates/bin/roost/src/vm/mod.rs#L41-L43) turns enum variants into commands, fields into arguments and doc comments into help text. Here's part of [the `Move` variant](../crates/bin/roost/src/vm/mod.rs#L119-L140).

```rust
Move {
    #[command(flatten)]
    which: Which,
    #[arg(long)]
    to: NodeRef,
    // …
    #[arg(long, conflicts_with = "cancel")]
    dry_run: bool,
    #[arg(long)]
    cancel: bool,
},
```

`flatten` brings in [the shared VM arguments](../crates/bin/roost/src/vm/mod.rs#L233-L252), here `web` and `--project demo`. `to: NodeRef` requires a value. The Boolean `dry_run` becomes the flag `--dry-run`. Clap rejects it together with `--cancel`.

### 2. Turn the arguments into a request

[The command handler](../crates/bin/roost/src/vm/mod.rs#L337-L362) builds a `MoveVm` and [passes it to the client](../crates/bin/roost/src/vm/mod.rs#L485-L496) alongside the path and query. The request looks like this.

```http
POST /v1/vms/web/move?project=demo

{"to":"attic","dryRun":true,"cancel":false}
```

[The declaration of that endpoint](../crates/portable/api/src/resources/vm/moving.rs#L14-L24) is beside the types of a move. Here's part of it.

```rust
/// Move a stopped VM to another node
VM_MOVE: "vm.move" Post "/v1/vms/{vm}/move"
    (VmPath, ProjectQuery, MoveVm) -> MoveReply
    {
        requires: VmConfigure,
        uses: [OnTarget(VmPower), Every(MoveObject), Spec(ByMove)],
        // …
    }
```

The comment is the summary in the catalogue and in the [OpenAPI reference](../crates/portable/api/src/openapi.rs#L66-L70). Below it are the operation ID, the HTTP method and URL pattern, and the types of the path, query, JSON body and response. Serde converts Rust fields like `dry_run` to JSON names like `dryRun`. `requires` is the permission that every move needs on the VM. `uses` lists the other checks in their order, and [`MoveObject`](../crates/portable/api/src/resources/vm/moving.rs#L35-L42) says what else a move touches and which permissions that takes. [`ByMove`](../crates/portable/api/src/rule.rs#L187-L198) is what the spec of the VM takes at the destination.

### 3. Implement the behavior

[`ops!`](../crates/portable/api/src/declare.rs#L17) turns the declaration into a typed constant, `VM_MOVE: Op<VmPath, ProjectQuery, MoveVm, MoveReply>`, and adds it to the list of operations, `OPS`. [The client](../crates/platform/client/src/client.rs#L425-L438) uses the constant to send requests. [The daemon](../crates/bin/roostd/src/api/vm/moving.rs#L73-L76) uses it to register the function that handles them.

```rust
routes.add(&ops::VM_MOVE, move_vm);
```

[Rust checks the handler's types](../crates/bin/roostd/src/api/routes.rs#L25-L33). [A test checks that every operation has a handler](../crates/bin/roostd/src/api/routes.rs#L136-L143). The handler [validates the request and checks permissions](../crates/bin/roostd/src/api/vm/moving/auth.rs#L117-L133) even for clients that bypass Clap, and [the destination checks them again](../crates/bin/roostd/src/api/vm/moving/auth.rs#L259-L290). The [move implementation](../crates/bin/roostd/src/api/vm/moving.rs#L341-L344) returns blockers on a dry run before starting the transfer.

### 4. Add an option or a mode

`switch_backend` is an option that takes a permission of its own. `cancel` is a mode that needs fewer. A new one goes to the same places.

1. Add the field to [`MoveVm`](../crates/portable/api/src/resources/vm/moving.rs#L48-L59). Prefer an `Option` with `skip_serializing_if = "Option::is_none"`, like `switch_backend`. The daemon then knows a client that says nothing from one that says no, and a request that doesn't use the option still works on an older daemon. A Boolean with a plain `#[serde(default)]` means false for every client that doesn't know it. It is also always sent, and a daemon refuses fields that it doesn't know, so every request of a new client fails on an older daemon. That is fine only for a field that comes together with its operation and whose absence can mean no, like `dry_run`.
2. Expose it in [the command](../crates/bin/roost/src/vm/mod.rs#L122-L140) and pass it on in [the command handler](../crates/bin/roost/src/vm/mod.rs#L337-L361). The CLI doesn't compile until it says what it sends.
3. If it takes another permission, add a variant with that permission to [`MoveObject`](../crates/portable/api/src/resources/vm/moving.rs#L35-L42). `Every` puts it into `uses`. The order of the rows is the order of the checks, and whoever is refused hears about the first that failed. The daemon compiles again once [`facts`](../crates/bin/roostd/src/api/vm/moving/auth.rs#L46-L76) says what the variant stands for in a request, and what a mode like `cancel` leaves out. `just schema` writes the new check into [what each operation asks for](permissions.md), and `just test roost-api` fails until you change [the reviewed facts](../crates/portable/api/tests/baseline/operations.jsonl) by hand. Skip this step for an option like `dry_run`, which changes no permission.
4. Refuse combinations that make no sense in [`validate`](../crates/bin/roostd/src/api/vm/moving/auth.rs#L100-L115), and implement the behavior in [`run`](../crates/bin/roostd/src/api/vm/moving.rs#L241).
5. Test the permissions [next to the rules](../crates/bin/roostd/src/api/vm/moving/auth.rs#L361-L413) and [at the destination](../crates/bin/roostd/tests/route_walk/moving.rs#L332-L355), and the behavior [with two daemons](../crates/tests/e2e/tests/moving.rs#L252-L302).
6. Decide whether it is a feature. A new field only shows in the difference of [the index](feature-index.json), and nothing asks whether it needs a key. If it is an outcome that a test can show by itself, [name it on the field](testing.md#naming-a-behavior), like [`#[doc(alias = "vm.move.cancel")]`](../crates/portable/api/src/resources/vm/moving.rs#L56-L58).
7. Run `just schema`.

## What reaches the catalogue?

[`just features`](../xtask/src/features/mod.rs#L204-L254) merges entries by exact key. A command contributes its own name and the operations that it is for, so the command and the operation both contribute `vm.move`. Names can also differ. `roost vm show` [calls `vm.get`](../crates/bin/roost/src/vm/mod.rs#L707-L710), so the catalogue lists `vm.show` and `vm.get` separately, and `vm.get` with `cli` among its sources.

Which arguments deserve their own key? The destination `--to` supplies data. Checking a move and cancelling one are independently testable outcomes, so we also track `vm.move.preflight` and `vm.move.cancel`.

| Where a change starts | How it gets a key |
| --- | --- |
| New runnable `roost` command | If an operation has the same name, the command is for that one. Otherwise its module says in `bindings` [which operations it is for](../crates/bin/roost/src/vm/mod.rs#L216-L231). [A test](../crates/bin/roost/src/main.rs#L275-L281) fails for a command that has neither, and checks [commands.json](../crates/bin/roost/commands.json). |
| API operation | The catalogue reads IDs directly from `OPS`, excluding node-only operations. |
| Backend capability | [`caps!`](../crates/portable/caps/src/catalogue.rs#L38-L48) generates `Cap::ALL` from entries like [`Pause => "lifecycle.pause"`](../crates/portable/caps/src/catalogue.rs#L149-L150). Each backend [declares what it offers](../crates/backends/vz/src/lib.rs#L60-L66) on a given host. |
| Storage operation | [`StorageCapability::ALL`](../crates/portable/types/src/platform.rs#L50-L72) includes `storage.snapshot`. [Pools advertise it](../crates/daemon/storage/src/pools.rs#L105-L126) separately from the user action `vm.snapshot.restore`. |
| Flags, request fields, configuration, agent actions or UI pages | [Put a key on the item](testing.md#naming-a-behavior) when these expose a distinct behavior. A documentation alias in lower case with a dot is a feature, such as `#[doc(alias = "vm.expiration")]`. Other examples are `agent.exec` and [`roostop.overview`](../crates/bin/roostop/src/rows.rs#L7-L22). |

Two [`VmSpec` fields](../crates/portable/spec/src/vm.rs#L17-L54), `ttl_seconds` and `on_expire`, share one workflow key, `vm.expiration`. [`CompleteSpec::needs()`](../crates/portable/spec/src/needs.rs#L14-L44) names every field so a new one forces a decision about backend requirements. **A new field or flag appears in [the index of inputs](feature-index.json).**

## When adding a behavior

1. Change the relevant Rust declarations and implementation, then run `just schema`. It writes every generated file, such as [the OpenAPI document, the JSON schemas and the Nix options](../xtask/src/schema.rs#L63-L85), [what each operation asks for](permissions.md), [commands.json](../crates/bin/roost/commands.json) and [the index of inputs](feature-index.json).
2. Check that the user outcome has a key. Add a workflow entry if needed.
3. [Link tests](testing.md#linking-a-test) to what they assert. Multiple tests can cover the same key and configuration. One [move recovery test](../crates/tests/e2e/tests/moving.rs#L250-L260) checks that cancellation works early (`shows`) and is rejected later (`refuses`).

```sh
just features --feature vm.move --target 'fake-x86_64>fake-x86_64'
just features --feature vm.move --missing-tests
```

The first command lists tests for a pair of simulated nodes. The second lists known move keys without a positive behavioral test on any configuration. Neither runs tests. See [testing Roost](testing.md) to run them and interpret results.
