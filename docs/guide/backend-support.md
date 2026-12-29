---
title: Backend capabilities
description: Compare the capabilities Roost offers for QEMU with KVM or HVF, Apple VZ and the test simulator.
---

Roost generates this table from offline tests that check placement, launch plans and guest hardware identity using simulated hosts. These tests start no guests. [Compare everyday tasks](/docs/backends/) or run `roost node capabilities` to see what your hosts offer.

- **Yes** means every working configuration in the tests offers the capability. **Varies** means some offer it.
- **Unavailable** means the backend declares it but all tested configurations disable it. A dash means none declares it.
- **Node** means the host needs an isolated image worker. Check `roost storage capabilities` for pool support.

A blocked backend offers nothing. The table excludes blocked configurations.

`ch` has no column because Roost can't run Cloud Hypervisor yet.

| Capability | KVM x86_64 | KVM ARM64 | HVF ARM64 | VZ ARM64 | Fake x86_64 | Fake ARM64 |
| --- | --- | --- | --- | --- | --- | --- |
| `boot.uefi` | Yes | Yes | Yes | Varies | Yes | Yes |
| `nvram.persistent` | Yes | Yes | Yes | Varies | Yes | Yes |
| `boot.direct-kernel` | — | — | — | Varies | — | — |
| `console.serial` | Yes | Yes | Yes | Yes | Yes | Yes |
| `abi.mac` | Yes | Yes | — | Yes | Yes | Yes |
| `net.reach-internet` | Yes | Yes | — | — | Yes | Yes |
| `net.reach-lan` | Yes | Yes | — | — | Yes | Yes |
| `abi.disk-serial` | Yes | Yes | Yes | Yes | Yes | Yes |
| `abi.smbios` | Yes | — | — | — | Yes | Yes |
| `identity.vmgenid` | Yes | — | — | — | Yes | Yes |
| `disk.overlay` | Yes | Yes | Unavailable | — | Yes | Yes |
| `disk.grow` | Yes | Yes | Unavailable | — | Yes | Yes |
| `boot.order` | Yes | Yes | Yes | — | Yes | Yes |
| `cpu.models` | Varies | — | — | — | Yes | Yes |
| `cpu.nested-off` | Yes | Yes | Yes | Yes | Yes | Yes |
| `cpu.nested` | Varies | — | Varies | Varies | Yes | Yes |
| `cpu.weight` | Varies | Varies | — | — | Yes | Yes |
| `stop.acpi` | Yes | Yes | Yes | Yes | Yes | Yes |
| `lifecycle.pause` | Yes | Yes | Yes | Varies | Yes | Yes |
| `lifecycle.reset` | Yes | Yes | Yes | — | Yes | Yes |
| `guest-channel.vsock` | Yes | Yes | — | Varies | Yes | Yes |
| `lifecycle.readopt` | Yes | Yes | Yes | Yes | Yes | Yes |
| `stop.cause.guest` | Yes | Yes | Yes | — | Yes | Yes |
| `stop.cause.panic` | Yes | Yes | Yes | — | Yes | Yes |
| `boot.cloud-init` | Yes | Yes | Yes | Varies | Yes | Yes |
| `net.forward` | Yes | Yes | — | — | Yes | Yes |
| `disk.materialize` | Node | Node | Node | Node | Node | Node |

## What varies

- **QEMU/KVM** on Linux depends on the host CPU, the KVM nesting setting and the CPU controller. The ARM64 tests use an emulated machine list.
- **QEMU/HVF** on Apple silicon needs EL2 for nesting. Disks must be raw and the VM must stop before a disk grows.
- **VZ** on Apple silicon depends on the bundled helper, kernel and initramfs, and host hardware. Direct boot and EFI can coexist. VZ supports full NAT but cannot restrict access to the internet or LAN alone.
- **Fake** simulates a backend for tests. Its offers describe the simulation only.

## Capability names

- `boot.uefi` — The guest boots through UEFI firmware.
- `nvram.persistent` — UEFI variables survive a restart.
- `boot.direct-kernel` — The VMM loads a kernel without firmware.
- `console.serial` — A serial console the host can read and write.
- `abi.mac` — The guest sees the MAC address from its identity.
- `net.reach-internet` — The guest reaches public addresses, and neither the local network nor the host.
- `net.reach-lan` — The guest reaches the local network, and not the host or what only the host reaches.
- `abi.disk-serial` — The guest sees the disk serial from its identity.
- `abi.smbios` — The guest sees the SMBIOS UUID from its identity.
- `identity.vmgenid` — The guest sees a VM generation id.
- `disk.overlay` — A disk can hold only what differs from an image (qcow2).
- `disk.grow` — The VMM can make a disk larger, also while the guest runs.
- `boot.order` — The spec says which disk the guest boots from.
- `cpu.models` — The guest sees the CPU model that the spec names.
- `cpu.nested-off` — The guest cannot run VMs of its own, however hard it tries.
- `cpu.nested` — The guest can run VMs of its own.
- `cpu.weight` — A VM gets the part of busy CPUs that its weight gives it.
- `stop.acpi` — The ACPI power button asks the guest to shut down.
- `lifecycle.pause` — The guest can be paused and resumed.
- `lifecycle.reset` — The guest can be reset without restarting the VMM.
- `guest-channel.vsock` — The host reaches vsock ports in the guest.
- `lifecycle.readopt` — A new controller can take over a running VMM.
- `stop.cause.guest` — A shutdown by the guest is reported as such.
- `stop.cause.panic` — A guest panic is reported as such.
- `boot.cloud-init` — The guest receives a read-only cloud-init seed.
- `net.forward` — The host can forward ports to the guest.
- `disk.materialize` — The node can make an independent raw disk from a verified image.
