# Saving an x86 guest during ACPI S3 sleep

On one Linux x86_64 KVM host, a minimal guest resumed from both ACPI S3
sleep and a QEMU pause after the original QEMU process exited. Its boot ID
and a random marker held in the guest process survived both tests.
This is a standalone experiment. Berth's current Q35 launch disables S3.
Local disk snapshots exclude guest memory.

## Run offline

Use an unprivileged account with access to `/dev/kvm` and at least 512 MiB
free under `/tmp`. Supply trusted local files. The script does no downloads.

- Python 3.11 or later, a C compiler with Linux glibc headers, `ldd` and
  GNU `cpio`.
- A local RC2 Linux bundle TOML with absolute paths for `qemu`,
  `ovmf-code` and `ovmf-vars`. Use the x86_64 QEMU 11.1 machine and
  matching firmware. A previous Berth end-to-end run may already have
  created `target/fixtures/berth-bundle`.
- A local x86_64 Linux bzImage with EFI boot, KVM guest support,
  initramfs, devtmpfs, serial console, sysfs, procfs, ACPI and suspend
  built in. The default is `/run/current-system/kernel`. The script builds
  its own initramfs with a small [PID 1](../../scripts/fixtures/sleep-init.c).
- For a stripped QEMU package, set `QEMU_ROMS` to a matching full QEMU
  installation's local `share/qemu` directory containing `linuxboot_dma.bin`.
  Omit `--rom-dir` when QEMU has its own ROMs.

From the project root, for example, run

```sh
scripts/slot vm 2 scripts/experiment-sleep-save --run \
  --bundle target/fixtures/berth-bundle \
  --kernel /run/current-system/kernel \
  --rom-dir "$QEMU_ROMS"
```

The explicit `--run` flag starts two tests in sequence. Each uses one vCPU,
256 MiB of guest RAM, private firmware copies, an initramfs root, no network
device, no guest disk and private Unix sockets for serial and QMP. No daemon,
existing VM or host sleep setting participates. The script limits the run to
120 seconds after obtaining a slot. It stops its own QEMU child and cleans its
private directory on ordinary exit, errors and handled interruptions.

## Evidence

A run on Linux 6.18.67 with the same guest kernel, QEMU 11.1.2,
`pc-q35-11.1`, KVM and RC2 OVMF gave these results. File sizes vary.

| Case | Guest and QMP before save | New QEMU process | Stream bytes |
| --- | --- | --- | ---: |
| Current S3 policy, `ICH9-LPC.disable_s3=1` | Linux listed only `[s2idle]`. Selecting `deep` failed with `EINVAL`. QMP `stop` emitted `STOP` and reported `paused`. | Restored `paused`. QMP `cont` emitted `RESUME`. | 134,208,281 |
| S3 enabled, `ICH9-LPC.disable_s3=0` | Linux confirmed `s2idle [deep]` before writing `mem` to `/sys/power/state`. QMP emitted `SUSPEND` and reported `suspended`. | Restored `suspended`. QMP `system_wakeup` emitted `WAKEUP`. The guest's suspend write returned successfully. | 134,657,921 |

Each source used QMP `migrate` to a private file. The script waited for
`query-migrate` to return `completed` and `query-status` to return
`postmigrate`, then quit QEMU and waited for process exit. An identical
launch with `-incoming defer` loaded the file with `migrate-incoming`
and reused the same private OVMF variables. A `RESUME` event during
incoming migration can still leave the guest suspended. Check the restored
run state before sending the wake command.

Look for two `PASS` lines. Each requires an interactive serial reply
after wake matching the original `READY` line. The guest rereads its kernel
boot ID and returns the original 64-bit marker from PID 1's memory.

## Recovery limits

The temporary migration stream contains unencrypted guest RAM. Use only
the disposable guest. A separate run sent SIGTERM to the script after the
first guest booted and verified that both the QEMU child and the mode 0700
directory disappeared. A hard kill or host crash can leave a private
`/tmp/berth-sleep-*` directory and a QEMU child. Confirm ownership and the
specific child's working directory before cleanup. The experiment provides
no durable checkpoint, retry or rollback after an interruption.

This proves same-host process replacement with identical CPU, firmware
and machine settings. The initramfs cases exclude persistent disks,
sidecars, guest-agent reconnection, device passthrough, version changes,
cross-node transfer or another backend. Product use would require fencing
a single owner, protecting saved memory, coordinating a matching disk and
firmware checkpoint, validating compatibility and recovering interrupted
saves and restores. Treat exposing S3 as a guest-visible hardware change.

## Debian with a writable root

Use the Debian 13 x86_64 fixture from `nix/fixtures.nix`. This variant
requires Python 3.11+, xorriso, two vCPUs, 1 GiB of guest RAM and 4 GiB of
free space for the temporary image and state. It uses the guest's own
kernel and EFI bootloader. The time limit is 400 seconds. Creating the
fixtures may fetch packages. The actual experiment needs no network.

```sh
just fixtures berth-bundle debian-cloud-image xorriso
scripts/slot vm 2 scripts/experiment-sleep-save --run \
  --bundle target/fixtures/berth-bundle \
  --debian target/fixtures/debian-cloud-image \
  --xorriso "$PWD/target/fixtures/xorriso/bin/xorriso"
```

The harness copies the fixture into its private directory and checks
the copy's SHA-256 before attaching it. A read-only NoCloud seed starts
a process that keeps a random UUID in a shell variable and synchronizes
a different UUID to the root disk. The host pauses the VMM, saves its
machine state and exits QEMU. The new QEMU must load paused with unchanged
SHA-256 hashes of the QCOW2 file and EFI store. The harness unlinks the
state file before continuing.

The original process must still report the same boot ID, shell variable and
disk marker. It synchronizes a second marker, then waits. The test stops
execution and quits QEMU. A cold boot must report a new boot ID and both
disk markers. This deliberately exercises a guest power cut after sync. It does
not demonstrate a graceful shutdown, automatic save on guest sleep or
recovery from mismatched disk generations. The same restrictions on
unencrypted temporary state apply.

Add `--orderly` to the Debian command to request guest shutdown from the
cloud-init hook after restore and after the cold boot. The harness drains
the serial console while it waits up to 150 seconds for each shutdown.
The harness requires the QMP shutdown reason `guest-shutdown`. The
overall limit for this variant is 650 seconds. A first attempt
without draining the console timed out after 15 seconds. With both
changes QEMU reported shutdown after 0.8 seconds. The original
timeout's cause is unknown.

On x86_64 KVM with QEMU 11.1.2 the power-cut run passed. The restored
process reported all three original values. The cold boot reported a
different boot ID and both file contents. This guest had two virtual
CPUs, no network device and no nested workload.

The final `--orderly` run on the same KVM host confirmed the QMP reason
`guest-shutdown` after restore and again after a fresh boot. Each took
0.8 seconds from the marker. The cold boot retained both disk writes.
