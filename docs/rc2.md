# Roost 0.1.0-rc.2 engineering plan

The goal is a private dogfood build. Keep the RC1 wire and storage fixtures readable. Keep an existing VM on the hardware it was promised until its owner explicitly requests a stopped conversion. A successful probe of a standalone hypervisor is evidence for developing a feature. Only a passing test through Roost qualifies it for a node offer.

Use the [current backend comparison](rc2-parity.md) for feature coverage
and the [guest setup guides](guide/index.md) for commands. The starting
matrices below record how the implementation was planned.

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
| [Roostop](#roostop) | Linux dashboard team and ferrum collectors | Read-only mixed-fleet overview, measured usage and permission-gated process inspection in the installed client | Planned for RC2 |
| Release | Linux integration and Mac tests | Independent reviews, RC1 compatibility, packages, negative tests, dogfood guide and lab checklist | Pending |

Merge reviewed slices privately against the common Mac baseline. Record Mac test results in [the hardware log](experiments/macos-rc2.md). The Linux team maintains portable spec, schemas, placement, daemon dispatch, KVM and HVF lowering. The Mac team maintains the VZ backend, Darwin runtime, user supervision and Darwin packages. Cross-test each other's commits before including them in a candidate. Never publish or tag the candidate.

## Backend matrix at the start of integration

| Host and backend | Guest | Boot | Control and networking | Remaining proof |
| --- | --- | --- | --- | --- |
| Linux QEMU/KVM x86_64 | x86_64 | q35 UEFI | QMP, serial, guest agent, filtered networking | Preserve RC1 behavior |
| Linux QEMU/KVM ARM64 | ARM64 | virt EFI planned | PL011 planned | ARM KVM hardware |
| macOS VZ | ARM64 Linux | Direct kernel, standalone EFI probe | hvc0, no NIC or explicit full NAT | EFI through Roost, vsock, reach policy and forwards |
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
roost node capabilities
roost vm show alpine
roost vm switch-backend alpine --to qemu --dry-run
roost vm switch-backend alpine --to qemu --reset-efi
roost vm start alpine
```

After boot, verify the same marker and serials and write a second marker. Stop the VM,
repeat with `--to vz` and verify both markers. A pending operation must finish before the
next step. If a probe or permission check fails, keep the source VM stopped and inspect
`roost vm show alpine` and `roost node show NAME` before retrying.

## Integrated dogfood checkpoint

This checkpoint supersedes the starting matrices for test planning. The current
node offers and the VM's applied ABI determine what an operator can actually do.
The first shared tree with supervised Mac pause, nesting tests and the Linux
sleep experiment is `64219d5ce`. It is an integration build.

| Area | Checked | Remaining work |
| --- | --- | --- |
| Placement | Signed host and guest architecture, accelerator, version, hard and soft selection, offline and missing offers. A changed preference keeps an existing pin. | Run the final binaries in a mixed physical fleet. Keep a blocked backend visible with its reason. |
| Linux | x86_64 KVM conformance passed 81 cases. Debian boots, serial console, CPU weighting and real fleet use through another node passed. | Repeat on physical ARM64 KVM and two distinct physical migration hosts. |
| Apple Silicon | Supervised ARM64 Linux on VZ and QEMU/HVF. Direct VZ boot, EFI, persistent disk, VM restart, pause, reattachment and nested workload probes. | Verify the exact packaged helpers. Check the [hardware log](experiments/macos-rc2.md) for limits on guest channels, networking, archive operations and boot inputs. |
| Portability | Both local switch directions and both transfer directions between isolated instances on ferrum, including interruption. Linux stopped moves use separate instances with real signed transport. | Check physical node failure and return. Preserve the explicit fresh EFI requirement. An x86_64 to ARM64 conversion is outside this profile. |
| Storage | RAW and QCOW2 conversion and export, Linux stopped snapshot rollback with a real Debian disk and EFI marker, APFS snapshot rollback on both Mac backends. | Repeat package tests, check free-space failures and keep unsupported attachment formats gated. See [storage](storage-portability.md). |
| Backups | Encrypted backup and restore as a new VM on both Mac backends with independent raw disks. Linux rejection tests cover mismatched firmware, placement and rollback at publication. | Repeat packaged tests with signed EFI layouts. Keep the [Mac limits](backups.md#back-up-a-mac-hosted-linux-guest) explicit. |
| Power | See the [lifecycle evidence](vm-lifecycle.md). Public pause, daemon reattachment and resume kept the boot and RAM markers. Linux refused pause on a still-running RC1 proxy until a stop and start. | Repeat on the final packages and on ARM64 KVM. Keep durable checkpointing experimental. |
| Deployment | Shared module settings, rendering and declared resources. Compared generated manifests. Tested a disposable user instance and evaluated Darwin jobs without activating them on the host. | An isolated Linux cold upgrade, restart and complete offline rollback passed on an interim build. Repeat with final packages. |
| Compatibility | Retained the RC1 fixtures and introduced a separate RC2 set. Interim Linux builds passed 2,433 workspace tests and all 116 opt-in cases across reruns. | Rerun checks on the assembled tree. Verify package identity, install, guest operations, backup recovery and cleanup. |

### Roostop

Ship the read-only `roostop` dashboard alongside `roost`. The dashboard team
owns the iocraft UI, shared telemetry contract, Linux measurements,
guest process support and client packaging on `rc2/berthtop`. The ferrum
team owns Darwin collectors and Apple Silicon validation against that
contract. The integration team checks both packages and the combined
fleet on the same revision.

* Reuse the CLI's login, instance selection, context, routing and access
  controls. Verify that a restricted account sees only the permitted
  nodes, VMs and activity. Refresh permissions and discard revoked data.
* Show health and recent activity across a mixed fleet. Label allocation
  separately from measured CPU, memory and I/O. Show recent samples as
  sparklines. Make partial coverage, unavailable counters and stale data
  visible. Never substitute zero for an absent measurement. Clear rate
  history on a restart, counter reset or identity change.
* Support sorted and filtered guest process drill-down with an explicit
  read privilege and a supporting guest agent. Do not grant or require
  `vm.exec`. Bound sampling and omit arguments and environment variables.
  Verify that neither `vm.read` nor `vm.exec` alone exposes process data
  through this API, ordinary status or logs. Check disconnected guests,
  older agents, a daemon reattaching to an older live proxy, PID reuse
  and a new guest boot ID within the same VM incarnation.
* Validate small SSH terminals, wide displays, resizing and clean exit.
  Check the installed binary on Linux and macOS, including a mixed fleet
  with a temporarily unreachable node. Keep older nodes usable when
  telemetry is unavailable.

### Release sequence

1. Merge only reviewed changes. Compare compatibility fixtures, generated API,
   manifests, current offers and backend denial paths. Keep the [parity
   audit](rc2-parity.md) with the release notes.
2. Run workspace, conformance and guest suites independently. Retain each
   failing case and its rerun. Include denied operations, interrupted copies,
   stale state, storage exhaustion and daemon restart.
3. Build from the checked revision. Check the client and node together on
   each host. Verify the isolated installer, distribution scans, version and
   helper signatures. Test a backed-up RC1 deployment and a complete rollback
   without allowing duplicate instances to run.
4. Give the tester the checksum, exact source revision, installation steps,
   recovery instructions and physical lab checklist. Keep the build private.
   Record any unsupported operations separately from tests awaiting hardware.

Track the [hardening checks for untrusted guests](untrusted-guests.md) separately
from the trusted-guest dogfood tests. Record results for each backend and deployment mode.

After dogfooding, prioritize measured gaps in guest tooling and isolation,
then storage providers and broader portability. Treat Rosetta, whole-system
emulation, [durable RAM saves](experiments/sleep-save.md) and
[live migration](experiments/live-migration.md) as experiments with separate
evidence. Do not use a successful stopped move as proof of live migration.

### First VM on Apple Silicon

The [Debian walkthrough](guide/mac-debian.md) covers the opt-in image worker.
On Darwin 27, VZ booted an owner-pulled Debian 13 ARM64 image over EFI.
QEMU/HVF booted a local import of the same image. Both retained a file after
a cold restart. The [hardware log](experiments/macos-rc2.md#debian-cloud-image-on-efi)
records the extra setup used for offline SSH. The standard Mac package
still requires a populated EFI volume or direct kernel boot.

RC2 packages the client, daemon, worker, proxy and signed VZ helper.
[nix-darwin](nix-darwin.md) can generate a runtime bundle from configured
inputs. [Standalone setup](macos.md#check-the-packaged-node) includes an
EFI-only VZ bundle and automatic per-user socket discovery. Verify these
defaults on a clean login before relying on them. The
[Alpine installer](experiments/macos-lab.md#install-a-persistent-alpine-guest)
used a direct-boot VZ guest to write a trusted disk image to an empty
volume and verify its SHA-256. An independent clone booted on both VZ and
HVF. This proves EFI boot and persistence. The separate guest-channel
tests used a specially provisioned guest.

#### First-VM acceptance test

Match the Linux first-VM workflow on a clean Apple Silicon login with
the packaged build. Start with ordinary SSH key setup and a trusted
Debian 13 ARM64 cloud image URL and SHA-256. No hand-written bundle, XDG
variables, kernel, initramfs, VM JSON, lab installer or external port
forward should be necessary. Each gate needs its own evidence.

1. **Runtime discovery in RC2.** Run `roostd user up`. The client must find that
   node and the daemon must find its signed runtime. Check ownership
   and isolation. Preserve explicit path, instance and bundle overrides.
2. **Image intake in the standard package.** The optional worker has passed
   the owner pull. Repeat with the standard package when available. Run
   `roost image pull debian-13 "$ARM64_URL" --arch aarch64 --sha256 "$SHA256"`.
   Check the trusted digest, architecture, capacity, disk format and EFI
   boot path. Isolate image handling. Reject unsafe backing references
   and clean up incomplete downloads. Try a wrong digest under a fresh
   name. It must create no usable image and leave `debian-13` intact.
3. **Automatic placement and guest access.** The current walkthrough specifies
   `--profile arm64-linux-v1` and uses the boot log. To close this gap, run
   `roost vm create web --image debian-13` and
   `roost vm ssh web`. Support the usual user and public key options
   when needed. Verify the expected account, host identity and
   `uname -m` output of `aarch64`. Never silently enable unrestricted
   networking to obtain access.
4. **Persistence.** In the guest, save a unique value to a file in the
   home directory and record `/proc/sys/kernel/random/boot_id`. Exit SSH,
   run `roost vm stop web`, confirm the stopped state, then run
   `roost vm start web` and `roost vm ssh web`. Require a changed boot
   ID, the same SSH host key and the original file contents. Leave the
   guest usable for normal work.
