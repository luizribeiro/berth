---
title: Follow an operation
description: Check a change in progress, recover from a timeout and find out why a request was denied.
---

Starting, stopping or deleting a VM can take time. The node doing the work keeps a record called an **operation**. You can check it even after closing your terminal.

## See what the node is doing

Run `berth op list`. Find a recent action, such as starting [your first VM](/docs/start/). Two columns identify different things.

- **ID** identifies this operation. Every start gets a new operation ID.
- **VM** identifies the machine. Its VM ID stays the same across starts.

Replace `OPERATION_ID` with the value from **ID**. The first command shows the individual steps. The second waits for a result and exits with an error if the operation failed.

```sh
berth op show OPERATION_ID
berth op wait OPERATION_ID
```

Add `--node` with the name of the node doing the work if you know it. With `-o json`, you can also see byte counts for steps that report progress and the deadline for a guest to shut down.

When you're ready to stop `web`, `berth vm stop web --no-wait` prints the operation right away. You can follow it with `op wait`. On guest commands such as `vm exec`, `--no-wait` skips waiting for the guest to become ready.

## Recover from a timeout

The CLI normally waits five minutes. Stop, restart and delete also allow time for guest shutdown. Set a different wait with `berth --timeout 10m op wait OPERATION_ID`.

If the CLI times out, the node may still finish. Check `berth op list` and `berth vm list` before retrying. A list only shows what you're allowed to see. If a node didn't answer, its results may be missing.

If `vm create` printed a **VM ID** for retry, look it up with `berth vm show VM_ID`. If the first request might still be running, retry through the same node or wait for it to finish. Repeat the original create command with the same name and `--id VM_ID`. Roost finds the existing VM or creates it if it's missing.

A **lock** keeps two operations from changing the VM at once. Check the steps before intervening. Only use [`vm unlock`](/docs/reference/cli/vm/unlock/) if the operation is stuck and nothing is working on it anymore. Releasing the lock marks the abandoned operation as failed.

## Watch changes and check access

An **event** records a change on one node. By default the stream starts with the next change. Follow new changes in the `default` project with one JSON object per line. Press **Ctrl+C** to stop.

```sh
berth events --project default -o json
```

Each event has a sequence number, `seq`. To resume on that node after event 42, add `--since 42`.

The **audit log** records access decisions, including who asked to do what, the target and the reason for the decision. Here `--since` takes a length of time. Look for recent denials in the last hour.

```sh
berth audit --denied --since 1h --limit 20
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

See the [CLI reference](/docs/reference/cli/) or add `--help` to a command. `berth version` shows both CLI and node versions. `berth completions zsh` prints a completion script for Zsh.
