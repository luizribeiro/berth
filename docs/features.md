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

`flatten` brings in [the shared VM arguments](../crates/bin/roost/src/vm/mod.rs#L255-L274), here `web` and `--project demo`. `to: NodeRef` requires a value. The Boolean `dry_run` becomes the flag `--dry-run`. Clap rejects it together with `--cancel`.

### 2. Turn the arguments into a request

[The command handler](../crates/bin/roost/src/vm/mod.rs#L359-L385) builds a `MoveVm` and [passes it to the client](../crates/bin/roost/src/vm/mod.rs#L507-L518) alongside the path and query. The request looks like this.

```http
POST /v1/vms/web/move?project=demo

{"to":"attic","dryRun":true,"cancel":false}
```

[The declaration of that endpoint](../crates/portable/api/src/resources/vm/moving.rs#L14-L31) is beside the types of a move. Here's part of it.

```rust
/// Move a stopped VM to another node
VM_MOVE: "vm.move" Post "/v1/vms/{vm}/move"
    (VmPath, ProjectQuery, MoveVm) -> MoveReply
    {
        requires: VmConfigure,
        uses: [
            OnTarget(VmPower),
            // …
            Each(MoveObject::Switched, VmCredentials),
            // …
        ],
        // …
    }
```

The comment is the summary in the catalogue and in the [OpenAPI reference](../crates/portable/api/src/openapi.rs#L66-L70). Below it are the operation ID, the HTTP method and URL pattern, and the types of the path, query, JSON body and response. Serde converts Rust fields like `dry_run` to JSON names like `dryRun`. `requires` is the permission that every move needs on the VM. `uses` lists the others in the order of the checks, and [`MoveObject`](../crates/portable/api/src/resources/vm/moving.rs#L42-L58) says what they are about.

### 3. Implement the behavior

[`ops!`](../crates/portable/api/src/declare.rs#L14) turns the declaration into a typed constant, `VM_MOVE: Op<VmPath, ProjectQuery, MoveVm, MoveReply>`, and adds it to the list of operations, `OPS`. [The client](../crates/platform/client/src/client.rs#L425-L438) uses the constant to send requests. [The daemon](../crates/bin/roostd/src/api/move_auth.rs#L168-L170) uses it to register the function that handles them.

```rust
routes.add(&ops::VM_MOVE, move_vm);
```

[Rust checks the handler's types](../crates/bin/roostd/src/api/routes.rs#L25-L33). [A test checks that every operation has a handler](../crates/bin/roostd/src/api/routes.rs#L128-L132). The handler [validates the request and checks permissions](../crates/bin/roostd/src/api/move_auth.rs#L172-L188) even for clients that bypass Clap, and [the destination checks them again](../crates/bin/roostd/src/api/move_auth.rs#L314-L345). The [move implementation](../crates/bin/roostd/src/api/moving.rs#L338-L341) returns blockers on a dry run before starting the transfer.

### 4. Add an option or a mode

`switch_backend` is an option that takes a permission of its own. `cancel` is a mode that needs fewer. A new one goes to the same places.

1. Add the field to [`MoveVm`](../crates/portable/api/src/resources/vm/moving.rs#L64-L75). `#[serde(default)]` lets older clients omit it. Run `just schema`.
2. Expose it in [the command](../crates/bin/roost/src/vm/mod.rs#L122-L140) and pass it on in [the command handler](../crates/bin/roost/src/vm/mod.rs#L359-L383). The CLI doesn't compile until it says what it sends.
3. If it takes another permission, add a variant to [`MoveObject`](../crates/portable/api/src/resources/vm/moving.rs#L42-L58) and a line to `uses`. The daemon compiles again once [`touched`](../crates/bin/roostd/src/api/move_auth.rs#L100-L126) says what the variant stands for in a request. A mode with other permissions, like `cancel`, is also a variant of [`MoveFacts`](../crates/bin/roostd/src/api/move_auth.rs#L49-L53). `just test roost-api` fails until you change [the reviewed facts](../crates/portable/api/tests/baseline) by hand. Skip this step for an option like `dry_run`, which changes no permission.
4. Refuse combinations that make no sense in [`validate`](../crates/bin/roostd/src/api/move_auth.rs#L151-L166), and implement the behavior in [`run`](../crates/bin/roostd/src/api/moving.rs#L238).
5. Test the permissions [next to the rules](../crates/bin/roostd/src/api/move_auth.rs#L416-L468) and [at the destination](../crates/bin/roostd/tests/route_walk/moving.rs#L332-L355), and the behavior [with two daemons](../crates/tests/e2e/tests/moving.rs#L252-L302).
6. If it is an outcome that a test can show by itself, [name it on the field](testing.md#naming-a-behavior), like [`#[doc(alias = "vm.move.cancel")]`](../crates/portable/api/src/resources/vm/moving.rs#L72-L74).

## What reaches the catalogue?

[`just features`](../xtask/src/features/mod.rs#L194-L258) merges entries by exact key. A command contributes its own name and the operations that it is for, so the command and the operation both contribute `vm.move`. Names can also differ. `roost vm show` [calls `vm.get`](../crates/bin/roost/src/vm/mod.rs#L729-L732), so the catalogue lists `vm.show` and `vm.get` separately, and `vm.get` with `cli` among its sources.

Which arguments deserve their own key? The destination `--to` supplies data. Checking a move and cancelling one are independently testable outcomes, so we also track `vm.move.preflight` and `vm.move.cancel`.

| Where a change starts | How it gets a key |
| --- | --- |
| New runnable `roost` command | Its module says in `bindings` [which operations it is for, and which it needs on the way](../crates/bin/roost/src/vm/mod.rs#L216-L253). [A test](../crates/bin/roost/src/main.rs#L268-L278) fails for a command without a binding, and checks [commands.json](../crates/bin/roost/commands.json). |
| API operation | The catalogue reads IDs directly from `OPS`, excluding node-only operations. |
| Backend capability | [`caps!`](../crates/portable/caps/src/catalogue.rs#L38-L48) generates `Cap::ALL` from entries like [`Pause => "lifecycle.pause"`](../crates/portable/caps/src/catalogue.rs#L149-L150). Each backend [declares what it offers](../crates/backends/vz/src/lib.rs#L60-L66) on a given host. |
| Storage operation | [`StorageCapability::ALL`](../crates/portable/types/src/platform.rs#L50-L72) includes `storage.snapshot`. [Pools advertise it](../crates/daemon/storage/src/pools.rs#L105-L126) separately from the user action `vm.snapshot.restore`. |
| Flags, request fields, configuration, agent actions or UI pages | [Put a key on the item](testing.md#naming-a-behavior) when these expose a distinct behavior. A documentation alias in lower case with a dot is a feature, such as `#[doc(alias = "vm.expiration")]`. Other examples are `agent.exec` and [`roostop.overview`](../crates/bin/roostop/src/rows.rs#L7-L22). |

Two [`VmSpec` fields](../crates/portable/spec/src/vm.rs#L17-L54), `ttl_seconds` and `on_expire`, share one workflow key, `vm.expiration`. [`CompleteSpec::needs()`](../crates/portable/spec/src/needs.rs#L14-L44) names every field so a new one forces a decision about backend requirements. **A new field or flag can still go uncatalogued.** The compiler doesn't require a feature key for it.

## When adding a behavior

1. Change the relevant Rust declarations and implementation. Run `just schema` for changes to [OpenAPI, JSON schemas or generated Nix options](../xtask/src/schema.rs#L60-L84), including changes to the [manifest](../crates/portable/api/src/manifest.rs#L19-L45) read by `roost apply`. Run `just matrix` after adding a command or backend capability, or changing which operations a command uses.
2. Check that the user outcome has a key. Add a workflow entry if needed.
3. [Link tests](testing.md#linking-a-test) to what they assert. Multiple tests can cover the same key and configuration. One [move recovery test](../crates/tests/e2e/tests/moving.rs#L250-L260) checks that cancellation works early (`shows`) and is rejected later (`refuses`).

```sh
just features --feature vm.move --target 'fake-x86_64>fake-x86_64'
just features --feature vm.move --missing-tests
```

The first command lists tests for a pair of simulated nodes. The second lists known move keys without a positive behavioral test on any configuration. Neither runs tests. See [testing Roost](testing.md) to run them and interpret results.
