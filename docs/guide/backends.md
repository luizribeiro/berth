---
title: Choose a host
description: Compare Linux with KVM and Apple silicon Macs with VZ or QEMU for booting, connecting to and moving Linux VMs.
---

[Boot Debian and log in over SSH](/docs/start/) with the default backend on either host. Linux uses QEMU/KVM. Apple silicon uses Apple's Virtualization framework (VZ) and boots Debian offline on Darwin 27. Choose QEMU with Hypervisor framework (HVF) on a Mac if you need boot order controls or a hardware reset.

If you only want to manage VMs on another computer, [install the client](/docs/installation/#manage-an-existing-fleet). The host that runs the VM determines which features you can use.

The Linux column covers x86_64 KVM. ARM64 Linux has emulated boot tests. Physical ARM64 KVM still needs verification. The Mac columns cover ARM64 Linux guests on Apple silicon.

Use trusted images and guests. If two people can't trust each other's workloads, give them separate hosts. On a Mac, run Roost under a private login.

## Get to a shell

<div class="backend-comparison">

| Task | Linux KVM | Mac VZ | Mac HVF |
| --- | --- | --- | --- |
| First boot | Debian cloud image | Debian cloud image or ARM64 kernel and initramfs | Debian cloud image or installed ARM64 EFI disk |
| Boot from EFI | Yes | Yes | Yes |
| Images the node accepts | Raw or qcow2 | On Darwin 27, raw or qcow2 | On Darwin 27, raw or qcow2 |
| Cloud-init | Yes | Yes | Yes |
| Serial console | Yes | Yes | Yes |
| `vm ssh` | Agent or SSH forward | Agent | No |
| `vm exec` and `vm connect` | [Guest agent](/docs/guest-agent/) | Guest agent | No |
| Outbound access | Offline, internet, LAN or all | Offline or full NAT | Offline |
| Forward ports | Yes | No | No |

</div>

Both Mac backends can [boot an installed Linux volume](/docs/macos/#boot-an-installed-system). The [temporary Mac shell](/docs/macos/#boot-linux-and-open-the-console) runs in memory. Restarting it discards files on its root filesystem.

The node verifies the [cloud image](/docs/images/) when you pull or import it. Both Mac backends attach only raw disks. When you create a VM, Roost expands a compatible qcow2 image into an independent raw disk automatically. On a Mac, image handling requires Darwin 27 and an image worker that passes its startup check. On macOS 27.0.1 with the standard package, a local owner [pulled Debian over HTTPS for VZ and imported the same file locally for HVF](/docs/mac-debian/). Both VMs booted twice from independent raw EFI disks and kept their files.

Both Mac backends can deliver cloud-init data. Only VZ has an agent channel. The standard VZ package supplies the ARM64 guest agent for first boot. Offline SSH also needs an SSH server in the guest and an authorized key. Enabling [VZ networking](/docs/macos/#choose-a-backend-for-other-guests) gives the guest access to the host and LAN.

## Storage and lifecycle

<div class="backend-comparison">

| Task | Linux KVM | Mac VZ | Mac HVF |
| --- | --- | --- | --- |
| Host service | systemd | launchd | launchd |
| Host boot | System mode | No | No |
| Pause and resume | Yes | Yes | Yes |
| Hardware reset | Yes | No | Yes |
| CPU weight | With host support | No | No |
| Disks | Raw or qcow2 | Raw | Raw |
| Grow a disk | Live if available | Stop first | Stop first |
| [Snapshots](/docs/snapshots/) | Stopped | Stopped | Stopped |
| Backup | `--stop` | Stop first | Stop first |
| [Restore](/docs/backups/) | New or in place | New VZ VM | New HVF VM |
| [Move a VM](/docs/portability/) | Compatible KVM host | ARM64 EFI guest | ARM64 EFI guest |

</div>

On a Mac, [switching backends](/docs/macos/#switch-an-installed-guest-between-backends) or [moving a VM](/docs/portability/#move-a-portable-arm64-guest) requires an explicit destination backend, a fresh EFI store and a guest that [meets the requirements](/docs/portability/#change-the-backend). An ordinary Debian VM on VZ normally can't switch to HVF because HVF has no channel for its guest agent. Transfers between VZ and HVF were tested with two instances on one Mac. Physical host-to-host transfers still need verification.

For nesting, check the specific host. Both Mac backends need hardware and runtime support. Turn nesting off before you change a VM's backend.

## Monitoring

[Roostop](/docs/roostop/) shows CPU, memory and network usage for reporting hosts. Linux also reports host disk I/O.

<div class="backend-comparison">

| Reading | Linux KVM | Mac VZ | Mac HVF |
| --- | --- | --- | --- |
| VM CPU and memory | Control group | Unavailable | Verified QEMU process |
| VM disk I/O | If reported | Unavailable | Verified QEMU process |
| Guest processes | Agent | Agent | No |

</div>

## Check your machine

The [backend capability matrix](/docs/backend-support/) compares the capabilities of the reference configurations. After [installation](/docs/installation/), check the guest architectures and limits each backend offers, then check what each storage pool can do.

```sh
roost node capabilities
roost storage capabilities
```

A `?` means the node hasn't supplied a usable answer. Check the reasons below the table and the pool's `WHY NOT` column. For [an image-backed ARM64 guest](/docs/mac-debian/#check-the-disk), look for `disk.materialize` on the backend and `storage.materialize` on the pool.

For an existing VM, run `roost vm compatibility NAME` with its name. It checks the VM's actual configuration against the available backends and [other hosts](/docs/portability/).
