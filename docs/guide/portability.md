---
title: Move a VM to another node
description: Check the destination, transfer a stopped VM with its disks and recover an interrupted move.
---

Stop a VM to move it with its disks. It keeps its ID, project, owner and disk serials. Both hosts need compatible hardware. An x86_64 guest can't move to ARM64.

Pausing keeps guest memory on the source host. Shut down the guest before a fleet move. Live migration is a standalone QEMU experiment and has no Roost CLI or API operation.

## Check the destination

Use the [two-node fleet](/docs/fleet/) with `debian-13` on `attic`. Check that `traveler` is unused. Only a [persistent VM](/docs/lifetimes/#create-a-vm-that-stays) can move.

```sh
roost --context home --via attic vm create traveler --image debian-13 --on attic --persistent
```

Once the guest is ready, stop it and check the destination.

```sh
roost --context home vm stop traveler
roost --context home vm show traveler
roost --context home vm compatibility traveler
roost --context home vm move traveler --to cellar --dry-run
```

`vm compatibility` runs a preview for each destination and lists what would prevent the move. If the VM has no recorded backend yet, start and stop it first. Roost uses the host's architecture when the VM doesn't specify one. The command reports `blocked` for a known incompatibility and `unknown` when it couldn't check, such as when a node is offline. A successful preview reserves nothing.

To move an existing VM, it must be persistent, created manually and use its own disks, with no pending changes or [snapshots](/docs/snapshots/). VMs with [guest grants](/docs/grants/), workers they created and their parents can't move. Leave room on both hosts.

## Transfer the VM

```sh
roost --context home vm move traveler --to cellar
roost --context home vm show traveler
roost --context home vm start traveler
```

Confirm the host is `cellar`, the VM ID and disk serials match, and any forwarded ports still work. The host address and port can change. The old host keeps the disks for seven days after confirmation to protect the handover. Keep separate backups.

To go back, stop `traveler`, preview the move to `attic` and repeat it without `--dry-run`. When finished, [delete the test VM](/docs/start/#optional-cleanup) using `--context home` and the name `traveler`.

## Change the backend

The move above keeps the VM's backend and virtual hardware. Roost calls this an **exact move**. To use another backend, [switch on the same node](/docs/macos/#switch-an-installed-guest-between-backends) or [name the backend when you move](#move-a-portable-arm64-guest). Both operations replace the EFI variables and need your consent with `--reset-efi`.

**Moving to or from a Mac always requires fresh EFI variables**, even between two nodes running VZ. For that move, use `--backend vz --dry-run` to preview it, then `--backend vz --reset-efi` to confirm.

A VM needs all of these for a switch or a move with `--reset-efi`.

- An ARM64 guest and ARM64 hosts.
- EFI boot with virtio drivers and a working fallback loader at `EFI/BOOT/BOOTAA64.EFI`. A preview can't check the loader inside the guest.
- The host CPU model with nested virtualization turned off.
- A boot disk the destination supports. VZ and QEMU/HVF require independent raw disks. Roost creates one automatically when you use an image on a Mac.

On Linux, a VM usually stores changes in a qcow2 overlay on top of the image. A move copies the full contents to an independent raw disk. A switch on the same node reuses the disk, so the new backend must support its format.

### Resolve blockers

The new backend must support the VM's network, devices and guest agent channel. Run `roost vm compatibility NAME` to see what is missing.

**The Debian VM from the first guide can't switch from VZ to QEMU/HVF.** VZ gives the [guest agent](/docs/guest-agent/) a communication channel called vsock. HVF can't provide it. The setting is fixed at creation and a clone keeps it. If you plan to switch later, create the VM without the agent and supply [cloud-init user data](/docs/mac-debian/) for a console login.

```sh
roost vm create flexible --image debian-13 --backend vz --agent off --persistent --user-data FILE
```

| Blocker | What to do |
| --- | --- |
| Guest agent | Create a new VM with `--agent off`. |
| Network access the new backend can't provide | Create the VM with `--network none`, or remove the card as shown below. HVF has no network cards. |
| `rerun-on-failure` on the way to VZ | Run `roost vm set NAME --run-strategy manual`. |
| Nested virtualization | Run `roost vm set NAME --nested off`. |
| Named CPU model | Run `roost vm set NAME --cpu-type host`. |

This command removes every network card from a VM.

```sh
echo '{"nics": {}}' | roost vm set NAME --file -
```

If `vm show` lists a pending change afterwards, start and stop the VM once. Then check compatibility again and preview the switch or move.

## Move a portable ARM64 guest

To move between VZ and QEMU/HVF, the VM must [meet the requirements](#change-the-backend) and own its independent raw disks. On each Mac, run the node under launchd and keep `roost-archive` alongside the VM proxy.

This workflow was tested with two isolated instances on one Mac. Physical host-to-host transfers still need verification. In a fleet with two Mac nodes, start with the [installed VZ guest](/docs/macos/#boot-an-installed-system) on the source node. Its boot volume is attached separately. Stop the guest, clone it so the copy owns its disks, and boot the copy once. Use an unused name for the clone.

```sh
roost --context home vm stop portable
roost --context home vm clone portable traveler-arm
roost --context home vm start traveler-arm
roost --context home vm console traveler-arm
```

Check that Linux boots, then leave the console with **Ctrl+]** followed by **.**. Stop the clone and preview moving it to QEMU on the second Mac, `studio`.

```sh
roost --context home vm stop traveler-arm
roost --context home vm move traveler-arm --to studio --backend qemu --dry-run
```

**The move replaces EFI variables and loses custom boot entries.** If the preview succeeds and you've checked the fallback loader, confirm with `--reset-efi`.

```sh
roost --context home vm move traveler-arm --to studio --backend qemu --reset-efi
roost --context home vm show traveler-arm
roost --context home vm start traveler-arm
```

## If a move is interrupted

Closing the terminal leaves the operation running. Repeat the same move to continue. Before the source gives up ownership, `roost --context home vm move traveler --to cellar --cancel` can keep the VM on `attic`.

Once ownership passes, bring both nodes online and let them finish. The VM can briefly disappear from lists. **Never force an unlock or start a second copy from the old disks.**
