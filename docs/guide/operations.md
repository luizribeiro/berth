---
title: Follow an operation
description: Check a change in progress, recover from a timeout and find out why a request was denied.
---

If you close the terminal during a VM start, stop or deletion, you can still check how it went.

For a live view of recent operations, press **6** in [Roostop](/docs/roostop/).

## See what the node is doing

On the [local instance](/docs/installation/#run-as-your-own-user), run `roost vm show my-first-vm`. Match its ID to the `VM` column in `roost op list`. Each start gets a new operation `ID`.

Replace `OPERATION_ID` with the value from **ID**. The first command shows the individual steps. The second waits for a result and exits with an error if the operation failed.

```sh
roost op show OPERATION_ID
roost op wait OPERATION_ID
```

In a [fleet](/docs/fleets/), add `--node` to target a specific host. With `-o json`, you can also see byte counts for steps that report progress and the deadline for a guest to shut down.

When you're ready to stop `my-first-vm`, `roost vm stop my-first-vm --no-wait` prints the operation right away. You can follow it with `op wait`. On guest commands such as `vm exec`, `--no-wait` skips waiting for the guest to become ready.

## Recover from a timeout

The CLI normally waits five minutes. Stop, restart and delete also allow time for guest shutdown. Set a different wait with `roost --timeout 10m op wait OPERATION_ID`.

If the CLI times out, the node may still finish. Check `roost op list` and `roost vm list` before retrying. A list only shows what you're allowed to see. If a node didn't answer, its results may be missing.

If `vm create` printed a **VM ID** for retry, look it up with `roost vm show VM_ID`. If the first request might still be running, retry through the same node or wait for it to finish. Repeat the original create command with the same name and `--id VM_ID`. Roost finds the existing VM or creates it if it's missing.

If a VM stays locked, inspect the operation steps first. Only use [`vm unlock`](/docs/reference/cli/vm/unlock/) if the operation is stuck and nothing is working on it anymore. Releasing the lock marks the abandoned operation as failed.

## Watch changes and check access

Stream new changes as JSON, one event per line. The VMs in these examples all use the built-in `default` [project](/docs/projects/). Press **Ctrl+C** to stop.

```sh
roost events --project default -o json
```

Each event has a sequence number, `seq`. To resume on that node after event 42, add `--since 42`.

To see why a request was denied, check the audit log for the last hour. Here `--since` takes a duration.

```sh
roost audit --denied --since 1h --limit 20
```

Add `--local` to ask only the node you contacted. Use `-o json` to look for a `requestId`. Identical denials within ten seconds can share one record. Read `count` for the number of attempts and `at` for the most recent one.

Each node keeps a bounded log. Allowed and refused requests have separate space, with two more shares for allowed and refused guest requests. As a share fills, its oldest entries go first. Save the output elsewhere if you need a lasting record.

## Use the CLI in scripts

| Exit code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Command failed |
| `2` | Invalid arguments |
| `3` | Access denied |
| `4` | Object missing |
| `5` | Timeout or unknown outcome |

`vm exec` passes back the guest command's exit code. A `5` from a program in the guest can mean something different.

See the [CLI reference](/docs/reference/cli/) or add `--help` to a command. `roost version` shows both CLI and node versions. `roost completions zsh` prints a completion script for Zsh.
