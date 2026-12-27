---
title: Move a VM to another node
description: Check the destination, transfer a stopped VM with its disks and recover an interrupted move.
---

A **move** transfers a stopped VM and its disks to another node. It keeps the VM's ID, project, owner and disk serials. The destination needs compatible hardware. Moving an x86_64 guest to an ARM64 processor isn't supported.

## Check the destination

Continue with the two x86_64 Linux nodes from [Your first fleet](/docs/fleet/), the administrator context `home` and `debian-13` on `attic`. Check that `traveler` is unused. Start it once on `attic` and let it finish booting before you shut it down.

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

`vm compatibility` checks the available nodes and backends. **Blocked** means Roost found a reason the VM can't go there. **Unknown** means it couldn't check, for instance because a node was offline. A successful dry run reserves nothing.

Use a persistent VM created by hand with its own disks, no pending changes and no [snapshots](/docs/snapshots/). A VM that creates other VMs through a [guest grant](/docs/grants/), its children and VMs with grants still attached can't move. Leave room on both hosts. Resolve any blockers before continuing.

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
