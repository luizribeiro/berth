# A live move between two QEMU processes

This standalone experiment boots one Linux guest and moves it while a process runs.
It uses two local QEMU processes, each with one vCPU and 192 MiB of RAM.
It makes no calls to Berth. Neither machine has a network interface.
A Unix socket inside a temporary directory carries the migration stream.

## Run the test

On Linux, use Python 3.10 or later, GNU cpio, and an installed x86_64 QEMU with
TCG, the pc-q35-9.2 machine, serial ports and BIOS files. Pass two local files
you trust.

* An x86_64 Linux bzImage with built-in initramfs support, devtmpfs, procfs,
  boot IDs, and 8250 serial console support.
* A static x86_64 BusyBox executable with sh, mount and fractional sleep.

For example, from the repository root on NixOS, with the path to a local
static BusyBox in `BUSYBOX`, run

```sh
python3 experiments/live-migration/run.py /run/current-system/kernel "$BUSYBOX"
```

Use `--qemu /path/to/qemu-system-x86_64` to select another binary for both
ends. By default the guest uses TCG and has no disk. No root access, KVM,
downloads or prebuilt guest image are needed.

Two optional flags work independently or together.

* `--kvm` uses KVM and the host CPU model. It requires access to `/dev/kvm`
  on an x86_64 host. The test checks the selected accelerator at both ends.
* `--disk` creates a 4 MiB raw file in the temporary directory. Both QEMU
  processes use this same file with normal QEMU locking. The kernel needs
  built-in `CONFIG_VIRTIO_PCI=y` and `CONFIG_VIRTIO_BLK=y` as the test
  initramfs has no modules. BusyBox needs `dd` with `conv=sync,fsync` and
  `status=none`.

With a kernel that has these drivers, run

```sh
python3 experiments/live-migration/run.py "$KERNEL" "$BUSYBOX" --kvm --disk
```

The script exits unsuccessfully if a check fails. It verifies that Linux PID 1
keeps counting during the copy, the destination stays paused, and the emulated
UART retains a byte written into its scratch register. After the source
process has exited, the destination resumes. The test requires the same Linux
boot ID and an unbroken counter across both serial logs.

With `--disk`, the guest writes the boot ID and counter to a fresh sector and
flushes the disk before printing each tick. The host checks every reported
sector while the destination is paused and again after at least four more
ticks there. Both processes exit before the script discards the file.

In a run with Linux 6.18.68 and QEMU 11.1.2 the source printed ticks 1 through
16, including 12 during migration. The destination printed ticks 17 through
20. The UART marker changed from 0 to 0x5a on the destination before it ran.
The 8 MiB/s limit makes it easy to observe progress. QEMU's reported downtime
excludes the deliberate wait before resuming the destination and cannot
predict application downtime.

With KVM, the shared disk, Linux 6.18.68 and QEMU 10.2.4, a run verified
sectors 1 through 16 at cutover and 1 through 20 after resuming. Twelve
ticks occurred during migration. TCG on the same setup verified sectors
1 through 15 and then 1 through 19.

## What a fleet move still needs

* **Ownership.** A local process exit is easy to confirm. Across hosts, block
  source starts durably, including autostart, and require an authenticated,
  persisted handover before resuming the target. Test cancellation, lost
  replies and restarts on both sides. A timeout alone cannot establish which
  node owns the VM. Protect the migration stream as it contains guest secrets.
* **Storage.** No disk contents travel over the migration socket here.
  Both nodes need consistent disks, backing images and UEFI
  variables. For local storage, mirror writes while the source runs, drain
  and verify final changes at cutover, then grant a single writer. A simple
  copy of a changing overlay can lose writes.
* **Networking.** A MAC address alone cannot preserve addresses, routes or
  existing connections. Reserve forwarded ports and plan how to move traffic
  and passt state. Test established connections across cutover.
* **Compatibility.** Check CPU features, machine version, firmware, device
  topology and supported migration formats before a move. This experiment
  uses one host and the same QEMU binary and accelerator at each end.
  KVM with the host CPU model makes no guarantee across hosts. Berth's current
  [QEMU device list](../../nix/bundle/x86_64.mak) identifies
  `VHOST_USER_VSOCK` as a blocker. A guest agent needs a migratable channel
  and reconnection handling. Also test dirty memory that changes faster
  than the link can copy it, and a bounded fallback to a stopped move.
