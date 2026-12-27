# A live move between two QEMU processes

This standalone experiment boots one Linux guest and moves it while a process runs.
It uses two local QEMU processes, each with one emulated CPU and 192 MiB of RAM.
It makes no calls to Berth. Both machines have no disks and no network interfaces.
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
ends. No root access, KVM, downloads or prebuilt guest image are needed.

The script exits unsuccessfully if a check fails. It verifies that Linux PID 1
keeps counting during the copy, the destination stays paused, and the emulated
UART retains a byte written into its scratch register. After the source
process has exited, the destination resumes. The test requires the same Linux
boot ID and an unbroken counter across both serial logs.

In a run with Linux 6.18.68 and QEMU 11.1.2 the source printed ticks 1 through
16, including 12 during migration. The destination printed ticks 17 through
20. The UART marker changed from 0 to 0x5a on the destination before it ran.
The 8 MiB/s limit makes it easy to observe progress. QEMU's reported downtime
excludes the deliberate wait before resuming the destination and cannot
predict application downtime.

## What a fleet move still needs

* **Ownership.** A local process exit is easy to confirm. Across hosts, block
  source starts durably, including autostart, and require an authenticated,
  persisted handover before resuming the target. Test cancellation, lost
  replies and restarts on both sides. A timeout alone cannot establish which
  node owns the VM. Protect the migration stream as it contains guest secrets.
* **Storage.** Both nodes need consistent disks, backing images and UEFI
  variables. For local storage, mirror writes while the source runs, drain
  and verify final changes at cutover, then grant a single writer. A simple
  copy of a changing overlay can lose writes.
* **Networking.** A MAC address alone cannot preserve addresses, routes or
  existing connections. Reserve forwarded ports and plan how to move traffic
  and passt state. Test established connections across cutover.
* **Compatibility.** Check CPU features, machine version, firmware, device
  topology and supported migration formats before a move. This experiment
  uses the same QEMU binary and TCG at each end. Berth's current
  [QEMU device list](../../nix/bundle/x86_64.mak) identifies
  `VHOST_USER_VSOCK` as a blocker. A guest agent needs a migratable channel
  and reconnection handling. Also test KVM, dirty memory that changes faster
  than the link can copy it, and a bounded fallback to a stopped move.
