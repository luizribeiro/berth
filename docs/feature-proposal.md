# Proposal for keeping Roost features discoverable

**Proposal only.** [How Roost features get built](features.md) describes today's code. Imagine Roost can already move a stopped VM. Now we want to check what would prevent the move without reserving resources.

```diff
 roost vm move web --to attic
+roost vm move web --to attic --dry-run
```

The first command moves the VM. The second asks what would block it. We call that check **preflight** and use `vm.move.preflight` to find it and its tests. Roost already ships this feature. The diffs replay adding it, with unrelated code omitted.

| Step | Today | Proposed |
| --- | --- | --- |
| Build the feature | Edit the CLI, request and daemon | Same Rust edits |
| Register it | Remember to add a name to a list | Connect the name to the inputs once. A workspace test catches unclassified inputs. |
| Test it | Name the behaviors each test checks | Same tests and keys |
| Find it | Know the key or search the CLI output | Also browse a generated page on GitHub by command, input or behavior |

## 1. Add the CLI flag

In [the Clap declaration](../crates/bin/roost/src/vm/mod.rs#L119-L140), keep the destination and add a mode.

```diff
     #[arg(long)]
     to: NodeRef,
+    /// Show what prevents the move without reserving resources.
+    #[arg(long, conflicts_with = "cancel")]
+    dry_run: bool,
```

Today [the command inventory](../crates/bin/roost/src/main.rs#L238-L268) sees `vm.move` before and after. Extend that test to record visible arguments from Clap in `commands.json`, including [global options](../crates/bin/roost/src/main.rs#L57-L89) like `--via` once at the root. Teach `just features` to read the expanded file. It can now tell that `vm.move --dry-run` is new.

## 2. Pass it through the API

Add a field to [the request body](../crates/portable/api/src/resources/vm.rs#L322-L334). Serde defaults an omitted Boolean to `false` here.

```diff
 pub struct MoveVm {
     pub to: crate::NodeRef,
     #[serde(default, skip_serializing_if = "Option::is_none")]
     pub switch_backend: Option<SwitchBackend>,
+    #[serde(default)]
+    pub dry_run: bool,
     #[serde(default)]
     pub cancel: bool,
 }
```

Bind `dry_run` in the [command handler](../crates/bin/roost/src/vm/mod.rs#L319-L345) and forward it.

```diff
-MoveVm { to, switch_backend, cancel }
+MoveVm { to, switch_backend, dry_run, cancel }
```

The [`ops!` declaration](../crates/portable/api/src/ops.rs#L272-L275) stays exactly as written. Both requests use `POST /v1/vms/{vm}/move` and the same types, permissions and handler. Run `just schema` as usual. The generated request schema now exposes `MoveVm.dryRun`.

## 3. Implement the behavior

Keep [authorization and validation](../crates/bin/roostd/src/api/move_auth.rs#L119-L141) in the daemon, including rejecting `dryRun` with `cancel`. On the [path that reaches the destination](../crates/bin/roostd/src/api/moving.rs#L329-L353), return its assessment before starting the transfer.

```diff
     reply.blockers.extend(remote);
+    if request.dry_run {
+        return Ok(reply);
+    }
     if !reply.blockers.is_empty() {
```

The real implementation also reports local blockers and an unreachable destination. The nodes can already inspect a move. No backend needs a new capability or guest boot for this check.

## 4. Make forgetting the catalogue entry visible

**Today**, a contributor adds [one string in `xtask`](../xtask/src/features/mod.rs#L198). Leaving it out can go unnoticed until a test names the key.

```rust
"vm.move.preflight",
```

**Under the proposal**, replace that string with one Rust entry in the same developer tool. This is the only new handwritten catalogue entry for preflight.

```rust
Behavior {
    key: "vm.move.preflight",
    summary: "Check what would block a move without reserving resources.",
    inputs: &[Flag("vm.move", "--dry-run"), Field("MoveVm", "dryRun")],
}
```

`Flag` and `Field` are variants of a Rust enum. They identify the exact command or schema that owns a name. Another command's `--dry-run` can mean something else. Ordinary inputs like the destination belong in a short list beside the relevant behaviors.

```rust
const MOVE_PARAMETERS: &[Input] = &[Flag("vm.move", "--to"), Field("MoveVm", "to")];
```

The proposed workspace test compares these decisions with the inputs Roost actually exposes. If we forgot the `Behavior` entry and refreshed the generated files, the test would still fail.

```text
Unclassified CLI flag    vm.move --dry-run
Unclassified API field   MoveVm.dryRun
Link each input to a behavior or mark it as a parameter.
```

Reject stale names and inputs marked as both behavior and data. Group shared arguments like `--project` for commands using the same VM selector. A new behavior can have zero tests and still appear in the catalogue.

The check can force a decision. A reviewer still needs to question whether an input marked as data changes behavior. Keeping these decisions in Rust lets us reuse Clap and the schemas without adding a TOML manifest, product attributes or a new macro.

## 5. Add assertions to a test

Extend [the existing two-node test](../crates/tests/e2e/tests/moving.rs#L146-L178). `CHECK` adds `--dry-run` to `MOVE`. The VM should still be on `home` before the actual move.

```diff
+    let plan: MoveReply = read(&home, &CHECK).await;
+    assert!(!plan.complete && plan.blockers.is_empty(), "{plan:?}");
+    at(&home, &web, "home").await;
     let moved: MoveReply = read(&home, &MOVE).await;
```

The test also checks a blocked request. Update its [test links](testing.md#linking-a-test) the same way today and under this proposal.

```diff
-#[ignore = "e2e; shows vm.move on fake-x86_64>fake-x86_64"]
+#[ignore = "e2e; shows vm.move vm.move.preflight on fake-x86_64>fake-x86_64; refuses vm.move.preflight on fake-x86_64>fake-x86_64"]
```

`shows` links a successful outcome. `refuses` links a rejection. Reuse the same two nodes and keep every test that checks this behavior on that configuration.

## 6. Find the feature and its tests

**Today** these commands list test links and identify gaps without running a guest.

```sh
just features --feature vm.move.preflight --target 'fake-x86_64>fake-x86_64'
just features --feature vm.move.preflight --missing-tests
```

**Under the proposal**, `just matrix` would refresh the CLI inputs and write `docs/feature-index.md` from the same catalogue. Commit it for GitHub. A new `xtask` test, `feature_index_is_current`, would compare the file with freshly rendered Markdown. Link to test files by path and print function names so line shifts are harmless. Here's one configuration with names shortened for space.

> **`vm.move.preflight`** · Check what would block a move without reserving resources.
>
> `roost vm move --dry-run` · `MoveVm.dryRun` · [Tests in moving.rs](../crates/tests/e2e/tests/moving.rs)
>
> | Configuration | Tests that check success | Tests that check rejection |
> | --- | --- | --- |
> | `fake-x86_64>fake-x86_64` (simulation) | Round trip, saved context, recovery, audit | Round trip |

Before any test links exist, show **No linked tests**. Label conditional checks and checks of a plan alone, which leave a gap in `--missing-tests`. Keep backend declarations separate. A link says nothing about whether a test ran or passed. Those observations belong to [execution reports](testing.md#running-tests-and-saving-evidence).

Agents can query today's JSON directly. For example, bind the output of `just features --feature vm.move.preflight --json` to `:catalogue` in SQLite to count test entries per configuration.

```sql
SELECT value ->> 'target' AS target, count(*) AS cases
FROM json_each(:catalogue, '$.tests')
GROUP BY target ORDER BY target;
```

## Where else does the check apply?

| Change | Today | Proposed |
| --- | --- | --- |
| New command, API operation, backend or pool capability | Clap, `OPS`, `Cap::ALL` or `StorageCapability::ALL` supplies the key | Keep automatic discovery. Reuse existing keys when linking inputs. |
| Another backend supports pause | Offer `Cap::Pause`, exercise [the shared scenario](../crates/tests/conformance/src/cases.rs#L113) and run `just matrix` | Same work. The index updates the configuration under `lifecycle.pause`. |
| VM expiration settings | Manually list `vm.expiration` | Link [`VmSpec.ttlSeconds` and `VmSpec.onExpire`](../crates/portable/spec/src/vm.rs#L36-L44) to that one key. |
| Behavior with no new input, such as exit codes | Manually list `cli.exit-codes` | Give it a summary and `inputs: &[]`. Review still has to notice new behavior behind existing inputs. |

Start with `vm.move`. Then expand the check to visible CLI arguments, public path and query parameters, request bodies and [manifest settings](../crates/portable/api/src/manifest.rs#L19-L45). Follow nested schemas and classify shared fields once. Include individual choices, too. For example, omitting `Value("OnExpire", "delete")` would flag `Unclassified choice OnExpire.delete` even if the field itself was already linked.

The largest one-time cost is reviewing existing inputs. Enable the check one area at a time and require an explicit decision for each new input in that area.
