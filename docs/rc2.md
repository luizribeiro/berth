# Berth 0.1.0-rc.2 engineering plan

The goal is a private dogfood build. Keep the RC1 wire and storage fixtures readable. Keep an existing VM on the hardware it was promised until its owner explicitly requests a stopped conversion. A successful probe of a standalone hypervisor is evidence for developing a feature. Only a passing test through Berth qualifies it for a node offer.

## Ownership and gates

| Milestone | Owner | Gate | Starting evidence |
| --- | --- | --- | --- |
| Architecture | Both teams | Agree on offer selection, runtime and storage boundaries | Reviewed on both hosts |
| Multi-backend admission | Linux core and node | Signed offers, shared selection, pinned dispatch and separately tested denial paths | One backend per daemon |
| ARM Linux | Linux QEMU and Mac runtime | Versioned virt machine, ARM KVM and HVF launches, readback, firmware and persistent root | Standalone TCG and HVF probes |
| Mac lifecycle | Mac team | VZ EFI and direct boot, storage, console, agent, networking, lifecycle and recovery | Managed VZ direct boot and isolated fleet |
| Storage | Linux storage and Mac filesystem | Pool facts, import/export, clone, growth, snapshots, conversion and verified restore | Linux file pools, overlays and reflinks |
| Portability | Both teams | Same-node switch, recovery, then two-way fleet transfer with a single owner | Standalone disk interchange only |
| Operations | Linux CLI and Mac packaging | CLI and API parity, NixOS, nix-darwin, upgrade and rollback | NixOS and a Mac plist probe |
| Release | Linux integration and Mac tests | Independent reviews, RC1 compatibility, packages, negative tests, dogfood guide and lab checklist | Pending |

Merge reviewed slices privately against the common Mac baseline. Keep the Mac work log in `macos/RC2.md`. The Linux team maintains portable spec, schemas, placement, daemon dispatch, KVM and HVF lowering. The Mac team maintains the VZ backend, Darwin runtime, user supervision and Darwin packages. Cross-test each other's commits before including them in a candidate. Never publish or tag the candidate.

## Backend matrix at the start of integration

| Host and backend | Guest | Boot | Control and networking | Remaining proof |
| --- | --- | --- | --- | --- |
| Linux QEMU/KVM x86_64 | x86_64 | q35 UEFI | QMP, serial, guest agent, filtered networking | Preserve RC1 behavior |
| Linux QEMU/KVM ARM64 | ARM64 | virt EFI planned | PL011 planned | ARM KVM hardware |
| macOS VZ | ARM64 Linux | Direct kernel, standalone EFI probe | hvc0, no NIC or explicit full NAT | EFI through Berth, vsock, reach policy and forwards |
| macOS QEMU/HVF | ARM64 Linux | Standalone EFI probe | QMP planned | Descriptor transport, supervision and normal distro boot |

A node shares one reservation ledger and runtime bundle across ordered offers. A hard `placement.require.backend` filters offers. A soft `placement.prefer.backend` orders compatible ones. Recheck after volume and host defaults resolve. The ABI pin selects an existing VM's backend even when offers change. Never silently fall back from a missing pin. Report the unsupported field, the reason and a usable remedy. Require positive evidence for every capability, including on older nodes.

## Storage and compatibility matrix

| Resource | Linux | macOS | Transfer rule |
| --- | --- | --- | --- |
| Sparse raw | Managed | VZ managed | Verify logical size and contents including holes |
| Managed qcow2 and overlays | QEMU | Standalone NBD probe | Resolve trusted bases at source, flatten and verify if needed |
| File clones | Reflink with sparse fallback | APFS planned | Treat a copy as independent only after durable completion |
| EFI variables | Managed per VM | VZ EFI probe | Preserve on compatible moves, require an explicit plan and fallback boot for a fresh store |
| VM identity | ABI pin and guest IDs | VZ machine ID plus guest IDs | Preserve VM ID, project, owner, disk serials, MAC and cloud-init identity |
| CPU and devices | Host or named models | Native ARM64 | Refuse incompatible architectures, required models, identity devices or missing isolation |
| Stopped migration | RC1 QEMU only | Blocked | Verify stage, fence, commit one owner, resume retries and allow cancellation before handover |

Test the portable ARM64 profile with EFI fallback, virtio block, stable disk identifiers, persistent root, console, no nesting, and no dependence on a specific PCI address. Start offline, then test identical guest tools, policy and forwarding. Repeat each direction across a restart and inject interruption, capacity failure, data corruption, denied permissions and loss of a peer. Never convert through restore-as or silently reset identity. A hardware test left open must be explicitly identified in the handoff.

Keep Rosetta, whole-system emulation, live migration, ASIF and additional import formats experimental. Defer macOS guests and native ZFS, LVM-thin, shared, distributed and object storage drivers.
