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

## Private integration checkpoint

The shared base at `7e4e05c75` includes the Mac EFI and APFS work, the Linux backend registry,
ARM and HVF lowering, the portable profile, node and storage inspection, image export and
the stopped-switch request. The release version selects a separate set of RC2 compatibility
samples. RC1 samples stay unchanged. The Linux workspace suite passed 2,357 tests at this
checkpoint, with 114 separate end-to-end tests excluded. This checkpoint is for integration testing.

| Gate | Evidence | Next check |
| --- | --- | --- |
| Node discovery | Signed host architecture and OS, guest architecture, QEMU accelerator and version, limits, missing features and blocked offers. Mixed fleet and offline status tests passed. | Confirm real mixed node output on both hosts. |
| Placement | A required backend excludes incompatible offers. Preferences permit fallback. An ordinary edit cannot change the hardware pin. | Compare a fleet plan against the actual selected backend after allocation. |
| Linux ARM | Three Alpine boots under TCG alternated PL011 and virtio console. The ext4 root marker and disk serial survived fresh EFI stores. Rebuild with `scripts/make-arm-fixture --help`. | Repeat on physical ARM64 KVM. TCG only checked the guest and device layout. |
| Mac | Managed VZ EFI boot and persistent variables passed on ferrum. The HVF descriptor probe saw a read-only seed. Darwin rejected the Linux QEMU core dump option. | Prove the corrected launcher, zero core dump limit, switches both ways and restart recovery. |
| Switching | Tests cover denied requests, replaced EFI storage, interrupted writes, rollback and a failure after publication of the launch. | Repeat on the Mac with the same installed guest. |
| Storage | Named image export compared byte-for-byte for raw and qcow2 on an isolated fake node. | Test independent materialization, quota, native cloning, conversion and restore on real filesystems. |
| Move and release | RC1 stopped moves remain the baseline. | Finish cross-backend admission, authorization, identity and recovery tests. Repeat package, upgrade and rollback gates on final sources. |

### Testing a stopped switch

Choose `--profile arm64-linux-v1` at creation, or set `placement.profile` to
`arm64-linux-v1` in the manifest. The profile uses ARM64 UEFI and the host CPU with nesting
off. Its defaults are manual restarts, no NICs and no agent installation. Explicit network or
agent requirements may limit the available destinations. The profile rejects requests for
an SMBIOS UUID or a VM generation ID. Use a disposable Linux
installation with `EFI/BOOT/BOOTAA64.EFI`, virtio block drivers and a root filesystem mounted
by UUID or label. Configure both `ttyAMA0` and `hvc0` if console access is needed.

For this manual check, use a guest with a shell. The automated Alpine fixture prints
`PRIOR` and `SAVED` and powers off. Stop the guest, disable autostart and finish pending changes first. Record its VM ID, disk
serials and a marker in the root filesystem. Check the proposed pin and the guest's fallback
loader before consenting to a fresh EFI store. The dry run cannot inspect the guest loader.
The confirmation discards the source firmware variables, including custom boot entries.
A later switch back creates another fresh store.

```sh
berth node capabilities
berth vm show alpine
berth vm switch-backend alpine --to qemu --dry-run
berth vm switch-backend alpine --to qemu --reset-efi
berth vm start alpine
```

After boot, verify the same marker and serials and write a second marker. Stop the VM,
repeat with `--to vz` and verify both markers. A pending operation must finish before the
next step. If a probe or permission check fails, keep the source VM stopped and inspect
`berth vm show alpine` and `berth node show NAME` before retrying.
