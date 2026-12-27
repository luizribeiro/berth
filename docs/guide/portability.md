---
title: Move a VM to another node
description: Check the destination, transfer a stopped VM with its disks and recover an interrupted move.
---

Stop a VM to move it with its disks. It keeps its ID, project, owner and disk serials. Both hosts need compatible hardware. An x86_64 guest can't move to ARM64.

## Check the destination

Use the [two-node fleet](/docs/fleet/) with `debian-13` on `attic`. Check that `traveler` is unused.

```sh
berth --context home --via attic vm create traveler --image debian-13 --on attic
```

Once the guest is ready, stop it and check the destination.

```sh
berth --context home vm stop traveler
berth --context home vm show traveler
berth --context home vm compatibility traveler
berth --context home vm move traveler --to cellar --dry-run
```

`vm compatibility` reports `Blocked` for a known incompatibility and `Unknown` when it couldn't check, such as when a node is offline. Resolve any blockers first. A successful preview reserves nothing.

To move an existing VM, it must be persistent, created manually and use its own disks, with no pending changes or [snapshots](/docs/snapshots/). VMs with [guest grants](/docs/grants/), workers they created and their parents can't move. Leave room on both hosts.

## Transfer the VM

```sh
berth --context home vm move traveler --to cellar
berth --context home vm show traveler
berth --context home vm start traveler
```

Confirm the host is `cellar`, the VM ID and disk serials match, and any forwarded ports still work. The host address and port can change. The old host keeps the disks for seven days after confirmation to protect the handover. Keep separate backups.

To go back, stop `traveler`, preview the move to `attic` and repeat it without `--dry-run`. When finished, [delete the test VM](/docs/start/#optional-cleanup) using `--context home` and the name `traveler`.

## If a move is interrupted

Closing the terminal leaves the operation running. Repeat the same move to continue. Before the source gives up ownership, `berth --context home vm move traveler --to cellar --cancel` can keep the VM on `attic`.

Once ownership passes, bring both nodes online and let them finish. The VM can briefly disappear from lists. **Never force an unlock or start a second copy from the old disks.**
