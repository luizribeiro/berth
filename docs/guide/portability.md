---
title: Move a VM to another node
description: Check the destination, transfer a stopped VM with its disks and recover an interrupted move.
---

Stop a VM to move it with its disks. It keeps its ID, project, owner and disk serials. Both hosts need compatible hardware. An x86_64 guest can't move to ARM64.

Pausing keeps guest memory on the source host. Shut down the guest before a fleet move. Live migration is a standalone QEMU experiment and has no Roost CLI or API operation.

## Check the destination

Use the [two-node fleet](/docs/fleet/) with `debian-13` on `attic`. Check that `traveler` is unused.

```sh
roost --context home --via attic vm create traveler --image debian-13 --on attic
```

Once the guest is ready, stop it and check the destination.

```sh
roost --context home vm stop traveler
roost --context home vm show traveler
roost --context home vm compatibility traveler
roost --context home vm move traveler --to cellar --dry-run
```

`vm compatibility` reports `Blocked` for a known incompatibility and `Unknown` when it couldn't check, such as when a node is offline. Resolve any blockers first. A successful preview reserves nothing.

To move an existing VM, it must be persistent, created manually and use its own disks, with no pending changes or [snapshots](/docs/snapshots/). VMs with [guest grants](/docs/grants/), workers they created and their parents can't move. Leave room on both hosts.

## Transfer the VM

```sh
roost --context home vm move traveler --to cellar
roost --context home vm show traveler
roost --context home vm start traveler
```

Confirm the host is `cellar`, the VM ID and disk serials match, and any forwarded ports still work. The host address and port can change. The old host keeps the disks for seven days after confirmation to protect the handover. Keep separate backups.

To go back, stop `traveler`, preview the move to `attic` and repeat it without `--dry-run`. When finished, [delete the test VM](/docs/start/#optional-cleanup) using `--context home` and the name `traveler`.

## Hardware profiles

A hardware profile fixes what a guest can count on across backends. You can leave it out for [an ordinary VM](/docs/start/). Choose one at creation with `--profile` or `placement.profile` in a manifest. You can't add or change it later.

Roost's maintainers define profiles in the `VmProfile` enum in `crates/portable/spec/src/placement.rs`. A new profile makes sense when guests need a different set of hardware guarantees that multiple backends can keep over time. Adding a distribution or a backend alone doesn't require one.

The only profile today is `arm64-linux-v1`.

- **Required hardware.** ARM64, the host CPU model, nesting off, EFI with persistent variables and a serial console. The guest needs virtio drivers and a working fallback loader at `EFI/BOOT/BOOTAA64.EFI`. When starting from an image, Roost makes an independent raw disk.
- **Defaults you can change.** The VM starts manually, has no network card and skips guest agent installation. Use [`--run-strategy`](/docs/virtual-machines/#decide-when-it-runs), [`--network` and `--reach`](/docs/networking/#limit-outbound-access) or [`--agent`](/docs/guest-agent/#choose-what-to-install) to override these defaults. Each destination must support your choices. For example, a VM that requires an agent channel can run on VZ but can't switch to QEMU/HVF.

Check `roost vm compatibility NAME` and preview the [switch](/docs/macos/#switch-an-installed-guest-between-backends) or move. A preview can't check the loader inside the guest.

## Move a portable ARM64 guest

For a stopped move between VZ and QEMU/HVF, use a VM created with [`--profile arm64-linux-v1`](#hardware-profiles) and independent raw disks owned by the VM. On each Mac, run the node under launchd and keep `roost-archive` alongside the VM proxy.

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
