# RC2 on Apple Silicon

The EFI and HVF work starts at `294fdb0` on `rc/macos-host`. The source version
stays at 0.1.0-rc.1 until release preparation. See [the setup guide](README.md)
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

## Work in progress

First bring EFI through the node and verify persistent variables and guest
data. In parallel build the Mac runtime, launchd dispatch and local Nix
outputs. Follow with image and APFS handling, guest connectivity and
agent, lifecycle and restore tests. Keep unsupported capabilities out of
offers until the corresponding end-to-end tests pass.

All tests use isolated instance paths and disposable disks. Do not use
personal signing identities, host activation, remote builders or uploads.
