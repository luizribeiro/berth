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

Here's [the entire API declaration](../crates/portable/api/src/ops.rs#L272-L275) for that endpoint.

```rust
VM_MOVE: "vm.move" Post "/v1/vms/{vm}/move"
    (VmPath, ProjectQuery, MoveVm) -> MoveReply
    [VmConfigure, Vm, Never, Host] { uses: MOVE_USES }
    "Move a stopped VM to another node";
```

This is input to [`ops!`](../crates/portable/api/src/ops.rs#L21-L55), a Rust macro that generates code at compile time. Read it one line at a time.

| Line | Meaning |
| --- | --- |
| 1 | Rust name `VM_MOVE`, operation ID `vm.move`, HTTP method and URL pattern. |
| 2 | [`VmPath` and `ProjectQuery`](../crates/portable/api/src/params.rs#L38-L76) supply `{vm}` and `?project=`. [`MoveVm` and `MoveReply`](../crates/portable/api/src/resources/vm.rs#L322-L346) define the JSON body and response. Serde converts Rust fields like `dry_run` to JSON names like `dryRun`. |
| 3 | Require `VmConfigure` on the VM, forbid guest callers and execute on the VM's host. [`MOVE_USES`](../crates/portable/api/src/ops.rs#L120-L129) lists additional permissions that may apply, such as using storage. |
| 4 | A summary shared by the catalogue and [generated OpenAPI reference](../crates/portable/api/src/openapi.rs#L14-L32). |

### 3. Implement the behavior

The macro produces a typed constant, `VM_MOVE: Op<VmPath, ProjectQuery, MoveVm, MoveReply>`, and includes its description in the list of operations, `OPS`. [The client](../crates/platform/client/src/client.rs#L425-L438) uses the constant to send requests. [The daemon](../crates/bin/roostd/src/api/vms.rs#L54) uses it to register the function that handles them.

```rust
routes.add(&ops::VM_MOVE, super::move_auth::move_vm);
```

[Rust checks the handler's types](../crates/bin/roostd/src/api/routes.rs#L17-L35). [A test checks that every operation has a handler](../crates/bin/roostd/src/api/routes.rs#L116-L121). The handler [validates the request and checks permissions](../crates/bin/roostd/src/api/move_auth.rs#L119-L141) even for clients that bypass Clap. The [move implementation](../crates/bin/roostd/src/api/moving.rs#L329-L353) returns blockers on a dry run before starting the transfer.

**Adding an option to the request body?** Usually the `ops!` entry stays as written. Add the field to `MoveVm`, expose it in Clap, pass it through the command handler and implement it in the daemon. For `dry_run`, `#[serde(default)]` lets older clients omit the field and get `false`.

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
