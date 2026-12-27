# RC2 on Apple Silicon

The EFI and HVF work starts at `294fdb0` on `rc/macos-host`. The integration branch
uses 0.1.0-rc.2 for compatibility testing. See [the setup guide](README.md)
for the direct Linux fixture. This log separates experiments from the features
available through the node.

## Architecture review

A user instance has one bundle and one state directory. The configured
backend order controls new placement. An applied launch owns its runtime
and backend. A restart, daemon crash or changed preference must keep the VM
on that backend or explain why it cannot run. A launchd job runs the node.
A separate job runs each proxy, which owns the VMM and its control sockets.

* VZ supports a node-provided ARM64 kernel and initramfs. EFI needs a distinct
  machine ABI and persistent variables. Use a Berth NVRAM volume for the latter
  so that provisioning, ownership and deletion follow the VM. Retain the VZ
  machine ID in the VM state directory. Losing either must fail a restart.
* HVF needs an ARM QEMU binary, matching 64 MiB EDK2 code and variable
  images, and inherited descriptors for storage, control, events and serial.
  Keep its pflash separate from the 128 KiB VZ store. The shared lowerer
  defines the argv. Resolve only the resources pinned by the launch.
* Use the existing backend IDs `vz` and `qemu`. Linux owns the ordered
  offers, placement, shared lowering, protocol, CLI/API, node and service
  changes. The Mac owns launchd, the runtime bundle and Apple-specific
  effects, Swift helper, VZ lowering, guest runners and Darwin packaging.
  A mixed node needs the backend choice before provisioning NVRAM.
* Retain the CPU, ABI, backup and transfer guards. An offline disk experiment
  does not establish machine identity or state portability. Live migration,
  Rosetta and TCG are experimental. macOS guests are deferred.

## Evidence on ferrum

| Revision or experiment | Result |
| --- | --- |
| `294fdb0` | The ad hoc signed helper booted ARM64 Linux 6.12.49. The user node passed serial, guest TCP, stop/start, restart, disk and identity persistence, launchd readoption and signed loopback fleet tests. |
| Standalone EFI | One boot disk alternated QEMU/HVF, VZ, QEMU/HVF and read-only VZ. Raw and qcow2 both passed. Eight Linux boots reported EFI, serial `BERTH-EFI-ARM64` and new kernel boot IDs. The guests exchanged a file on the EFI partition. The root was a BusyBox initramfs. |
| Standalone NBD | A private Unix socket served qcow2 to VZ, including a backing chain and forced read-only attachment. Use explicit write-through. No explicit FLUSH was observed, and power-loss durability is unproven. |
| Standalone devices | A virtio socket round trip, read-only virtiofs, balloon adjustment, in-memory pause and resume worked. Saving machine state failed with VZ error 11. |
| Standalone HVF descriptors | QEMU 11.1.2 on `virt-11.1` with `-cpu host` booted raw and qcow2 EFI guests via three `-add-fd` sets. Inherited Unix listeners negotiated two QMP sessions, reported RESUME after cont, and delivered an interactive hvc0 through virtio-serial-pci and virtconsole. |
| Packaging experiment | A copied signed helper retained its entitlement in the Nix store. A scratch nix-darwin user agent evaluated without activation. |

## Implementation log

| Reviewed commit | Verification on ferrum |
| --- | --- |
| `7be5c2b` | Architecture review and HVF descriptor experiment above. |
| `13f125e` | Ad hoc signed VZ helper and reproducible EFI fixture. Direct and EFI modes both booted twice. The EFI guest recovered a random value from efivarfs and a second disk with a 20-byte serial. Damaged headers, missing stores and hard links were refused. |
| `1309ade` | The pinned backend selects `CreateVzNvram`. Private protocol 6 appends opcode 10 and retains the v5 fixture. Linux and system mode refuse the operation. The 19 protocol and 96 host-effects tests passed. Node admission passed 27 of 28 tests. Its privileged-port test assumes Linux procfs. Cross-checked Linux targets locally with Cargo and Zig. |
| `3dc420c` | VZ lowering passed 4 tests. Proxy passed 78 tests plus two real Linux guest tests. Berth created a 128 KiB variable store, booted the read-only EFI disk twice, persisted guest variables and data and refused missing or corrupt stores. The signed fleet placed direct Linux on VZ and explicit boot order on the fake node. Both rejected x86_64 and incompatible moves. |
| `9b54625` | Merged the reviewed Linux selection, ARM and storage work through `1a8f6b3e9`. Darwin built the node, client and proxy. The 61 QEMU backend tests, 27 node capability tests and private two-node fleet passed. |
| `a01be01` | APFS cloned private volumes and kept the source independent. The sparse fallback and 97 host effects tests passed. |
| `eda3253` | Bundle checks distinguish EFI alone from direct boot and validate the optional HVF program and two 64 MiB flash images. |
| `b6e019c`, `1c46cda`, `0e8afe8` | VZ connected a static Linux guest agent via virtio sockets. Hello, report, command execution and a second boot passed. The signed helper passed 30 consecutive pairs of duplex streams. |
| `3bc90bb`, `f8c7a26` | Integrated private Linux revisions `663b04b52` and `7e4e05c75`. The latter supplies the RC2 version, portable profile, backend switching, capabilities and the Alpine fixture. |
| `7c398be` | VZ guest reads the pinned seed as read-only on both boots. HVF also reported the expected seed serial, contents and read-only bit. A seed read alone cannot verify cloud-init completion. |
| `e52cd21` | HVF runner booted twice using the pinned QEMU 11.1.2 binary and inherited sockets. The QEMU child had zero soft and hard core limits, with parent limits unchanged. Pause, resume and persistent storage passed. The Linux lowerer omits the unsupported `dump-guest-core=off` machine property on HVF. |
| `4bf0496` | All 11 archive tests passed. A private worker restored encrypted raw disk data and excluded concurrent runners. The end-to-end backup gate remains closed. |
| `eebfd27` | Ordered user jobs for VZ and HVF, private launchd recovery, direct Linux and EFI lifecycle tests passed. Both backend orders were exercised. |
| `f178764` | Merged private Linux `f9bebd241` with protocol 7, materialization, compatibility and signed portable moves. Darwin rebuilt the node, client, proxy and archive worker. |
| `ce4adba` | VZ pause and resume passed eight cycles, a command queued while paused, power-button and forced shutdown while paused. The proxy passed 84 ordinary tests and 5 VZ guest tests. |
| `a99c92b` | The [Nix module](nix.md) check passed offline. nix-darwin 26.05 evaluated a user plist that passed plutil. No activation. A local cached-toolchain build signed all four executables. The unmodified offline package plan needed 2,288 derivations and was not built. |
| `43cf900` | The Alpine switch harness passed both orders with compatibility checks, explicit resets, operation replay, unchanged raw volume, new firmware volume and cleanup. |
| `b364350` | All three move and archive fence tests passed. They cover stale operations, retirement, release, lingering VMM locks and direct entry to VZ, HVF and the HVF child. HVF booted twice with the checks. |
| `98c9b0b` | 105 host effects and 11 archive tests passed. The separate launchd test read and restored encrypted raw data without an applied launch. A waiting worker was replaced after simulated daemon loss. A concurrent move and opposite archive job were refused. |
| `41a15b9` | 35 backup tests passed on APFS using F_FULLFSYNC on files and directories. Linux test targets cross-checked locally. The node gate stays separate. |
| `35cb2ef` | Four networkless EFI boots with the Nix-built helper verified the DMI identity, firmware variable and disk serial independently. |

## Switching evidence

On ferrum a disposable Alpine Linux 3.25.1 EFI disk booted with a real ext4
root through the daemon. VZ → HVF → VZ kept serial `3UK55ZBDF5TIQX6F`.
HVF → VZ → HVF kept `BTACQRTMTKDLGXDN`. Each guest logged `/dev/hvc0`,
read the previous UUID and committed a new one. Each switch required an
explicit EFI reset. Dry runs kept the resource version, and repeating a
completed switch reported no change.

An interrupted HVF → VZ change recovered operation
`01a2b674-2988-7fdf-8bf0-075865c21c22` after launchd restarted just the
test node. The guest retained serial `5HF5MGBHYVE2IUNA` and the previous
value through the next two boots. A separate delayed reply test hit the CLI
timeout before receiving the pending result. The daemon journal was intact.

On `f178764` both directions passed again with the new compatibility command
and launchd recovery. Test serials were `A7DH5E3E7VSUAJHP` and
`TINSFEA6P3XZJKDZ`. The underlying disk ID, inode, size and modification
time stayed unchanged across each switch. A fresh VZ EFI store was 128 KiB
and an HVF store 64 MiB.

## Guest-visible identity

Linux EFI exposes the VZ identifier through the DMI `product_uuid` and
`product_serial` files. Both survived restart and a copy of the opaque
`vz-machine-id` file. A fresh file changed both, with the disk serial and
EFI variable unchanged. The direct-boot test kernel exposed no DMI.
The representation on this host was 70 bytes. Never depend on its size
or derive it from the DMI strings. An exact move needs to carry the
validated opaque value under the source fence and durably install it before
the receiving VM boots. Do not run both copies at once.

## Interfaces and remaining gates

* VZ forwards and restricted networking need enforcement tests. Keep HVF
  networking and vsock disabled. Verify actual cloud-init and guest agent
  installation on a distribution image.
* The Linux branch owns the shared API, placement and conversion logic.
  A reset discards firmware state. The volume serial and Berth VM ID survive.
  No result here establishes live migration or cross-architecture execution.
* Verify the backup service and a signed two-node transfer, including
  interruption and recovery. Gate portable moves on the runtime and raw
  disks, plus the explicit ARM64 profile and backend selection. Keep
  ordinary VZ moves and node backups blocked until identity is addressed.
* Two concurrent sandboxed inspection probes read only the test input
  and refused sibling access, file creation, network bind and fork.
  Darwin refused the 64 MiB address space and data limits. Verify bounded
  parsing and child containment before enabling image operations.
* The cached package build used local Swift, SDK, registry and install
  overrides. Repeat with the stock inputs when available. Test HVF
  overlays with a checked managed base before offering them.

All tests use isolated instance paths and disposable disks. Do not use
personal signing identities, host activation, remote builders or uploads.
