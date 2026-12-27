# VM power and sleep

These are proposed semantics for the lifecycle across backends. The implementation
column distinguishes the existing CLI, internal controls and future work. Check
`berth node capabilities` and the VM's own running configuration before relying on
a feature. A running VM can have an older plan than the current node offers.

## Power operations

| Intent | Outcome | Implementation |
| --- | --- | --- |
| Cold start | Boot the stopped VM from its disks with its pinned hardware, persistent EFI and current allowed settings. | `berth vm start` |
| Graceful shutdown | Ask the guest to shut down, then force power off if the grace period expires. Inspect the last stop reason. | `berth vm stop`, configurable `--grace` |
| Wait without forcing | Return a timeout if the guest refuses. Keep running and let the operator decide. | Proposed explicit policy. A grace period alone does not promise this. |
| Power off | Terminate execution even if the guest is unresponsive. Warn that unsaved data can be lost. | `berth vm stop --force` |
| Guest reboot | Let the guest OS shut down and boot inside the existing VM. Observe a new boot without applying pending hardware changes. | Guest action. Agent and backend support vary. |
| Hardware reset | Reset immediately in the same VMM. RAM and outstanding writes can be lost. | `berth vm reset` requires `lifecycle.reset`. VZ lacks it. |
| Restart or power cycle | Stop and start a fresh VMM, applying pending settings. A forced cycle skips graceful shutdown. | `berth vm restart`, optional `--grace` or `--force` |
| Pause and resume | Stop vCPU execution and resume the same run. RAM, disks, ownership and capacity remain allocated. | `berth vm pause` and `berth vm resume` require `lifecycle.pause` and the guarded proxy protocol. |
| Sleep and wake | The guest suspends its own devices and execution. Wake it through the appropriate emulated signal. | QEMU reports guest suspension on some machines. Only the standalone x86 S3 test verified wake. |
| Guest hibernate | The OS writes memory to its own disk and powers off. The next compatible boot restores that image. | Guest-dependent. Preserve disk, firmware and hardware identity. |
| Save and restore | Persist CPU, RAM and device state, close the VMM and release RAM. Restore against the exact coupled storage state. | Experimental investigation. A stopped disk snapshot cannot recover running applications. |
| Discard saved state | Explicitly abandon unsaved work, then allow a cold boot. | Future destructive operation with separate authorization and audit. |
| Freeze and thaw | Quiesce filesystems for a short backup window while the guest agent still runs. | Future guest cooperation with a bounded automatic thaw. |

A guest reboot, hardware reset and VMM restart have different consequences for
pending changes. A backend that lacks one should report that fact and explain
the alternatives. Never substitute a reset or forced shutdown automatically for
a request that promises to preserve RAM.

## Pause a running VM

Use a disposable VM. Verify that its phase is running, then record its
`status.incarnation`, boot ID and a value kept in guest memory. On a Linux
guest with a working agent, check the boot ID before and after using
`berth vm exec web --no-stdin -- cat /proc/sys/kernel/random/boot_id`.
Use a private marker on a tmpfs such as `/dev/shm` to check memory.

```sh
berth -o json vm show web
berth vm pause web
berth -o json vm show web
berth vm resume web
berth -o json vm show web
```

Both commands require `vm.power`. The HTTP equivalents are
`POST /v1/vms/{vm}/pause` and `POST /v1/vms/{vm}/resume`. Each takes an
optional `project` query parameter and no request body. A 202 response
identifies the operation. Follow it through completion. By default the CLI
waits for the result. Use `--no-wait` for acceptance only.

During a user pause, look for the paused phase and the condition that
recommends resume. Desired power remains running. After resume, the
incarnation, boot ID and in-memory value should be unchanged. Do not
use SSH or a guest agent as a health check during pause. A paused VM
cannot answer. New exec and connect requests are refused. The serial
console remains available. A paused VM also cannot participate in a stopped move.

A user resume cannot clear guest sleep, a disk fault or a watchdog pause.
Check the conditions and correct the cause. If control is unknown, wait
for the controller to reconnect before retrying. Resume the VM before
asking it to shut down gracefully. A forced stop discards memory.
An older proxy may advertise pause but lack guarded operations. Schedule
a stop and start with the updated runtime before using these commands.

## Saving when the guest sleeps

Keep this policy off by default. A watcher can be an external client consuming
events or a durable node policy. The launch command may exit while the proxy
and guest keep running. A disconnected console, low CPU usage and lack of an
agent heartbeat are all insufficient evidence of guest sleep.

1. Observe a positive sleep event on the correct VM and run. Confirm that it
   is still asleep. Guest suspend-to-idle may produce no VMM event. Use a
   cooperating guest if no reliable platform signal exists. Treat guest
   hibernation separately to avoid saving the same memory twice.
2. Check support for saving **this configuration** and subsequently waking
   it. Recheck nested virtualization, device attachments, CPU features,
   capacity, limits and the requested wake sources. A stopped VMM cannot
   deliver its own timer, network or input event.
3. Reserve space and acquire an exclusive operation lock. Block competing
   starts, migration, backup, snapshot restore, mutation and disk access.
   Abort the save if a wake wins the race. Never let a guest request bypass
   quota or force repeated unbounded saves.
4. Save to private storage. Encrypt and authenticate RAM and device state.
   Couple them to the exact disk generations, firmware, machine identity,
   backend, CPU and ABI. Commit only after verification and durable writes.
   On failure retain the original live instance whenever possible and report
   its actual state.
5. Close the old VMM and release RAM only after publication. Keep disk
   ownership fenced. On interruption reconcile the journal with the owning
   process before deciding which instance may run.
6. On wake, restore paused, verify bindings and ownership, then resume.
   Deliver a separate guest wake when required. If restoration fails, retain
   the save and explain how to retry. Never silently cold boot. Prevent reuse
   of an old save once execution can have changed the disk.

[QEMU's control protocol](https://www.qemu.org/docs/master/interop/qemu-qmp-ref.html)
distinguishes guest sleep, disk hibernation and wake events. A wake operation
depends on the machine's advertised support.
[Apple's configuration check](https://developer.apple.com/documentation/virtualization/vzvirtualmachineconfiguration/validatesaverestoresupport%28%29)
is separate from pause. [libvirt managed save](https://www.libvirt.org/manpages/virsh.html#managedsave)
is a precedent for restoring on the next start.

### Linux KVM experiment

A [standalone x86_64 test](experiments/sleep-save.md) ran a Linux 6.18.67 initramfs on QEMU 11.1.2
with q35, OVMF, one vCPU and 256 MiB. With S3 explicitly enabled, Linux
entered deep sleep. QEMU emitted `SUSPEND`. The test wrote a local migration
stream, terminated the original VMM and restored into a fresh process.
The restored machine still reported `suspended`. After `system_wakeup`, the
guest retained its boot ID and a random token kept in process memory.

Berth's x86 machine pins `ICH9-LPC.disable_s3=1` and
`ICH9-LPC.disable_s4=1`. In the control with S3 disabled, Linux offered only
suspend-to-idle. A host pause, save, process replacement, restore and
continue preserved the same markers. Neither run had network devices or a
persistent root disk. Neither establishes safe support for an ordinary
Berth VM. Do not change an existing VM's sleep hardware silently.

### Debian disk persistence

The [Debian variant](experiments/sleep-save.md#debian-with-a-writable-root)
restored a paused Debian 13 VM with a writable QCOW2 root and persistent
EFI on the same KVM host. The restored process kept its shell variable,
boot ID and first disk marker. A cold boot after a second synchronized
write and guest power cut recovered both markers with a fresh boot ID.
The first orderly shutdown attempt timed out. A second test that drained
the serial console and allowed a longer wait verified guest-requested
shutdown after restore and the next boot. These results cover an offline
test VM on the same host.

### Apple Silicon experiments

On ferrum, QEMU 11.1.2 with HVF, two virtual CPUs, 512 MiB, no NIC and EL2
disabled restored a local migration stream into a fresh, paused process.
After continue, Linux retained the boot ID, a RAM-only marker, the disk
serial and both CPUs. The disk and EFI hashes matched. With nesting
enabled, the inner KVM workload failed after restore with KVM exit reason 17 even
though the RAM check passed. A successful outer guest resume cannot
qualify a VM running an inner hypervisor.

A separate ferrum sweep passed VZ configuration validation for 31 valid configurations. Actual
save attempts failed with VZ error 11 (permission denied) even with
a writable destination and a minimal device set. The original guests
resumed with their boot ID and RAM marker intact. No file was available
for a restore. The [probe](../scripts/macos/probes/test-vz-save) exercises minimal,
direct-boot and EFI guests and requires a fresh helper process to verify
the boot and memory markers.

### When to report support

Do not infer a durable save capability from pause, live migration support
or successful configuration validation. Require a save followed by restore
in a new process on the target host, with the same CPU, accelerator, machine
version, firmware, nested mode and device set. Include a workload check
for every guest-visible service. Recheck the actual VM before accepting
an operation. Keep ordinary start and backup restore distinct from resuming
a saved run. Berth has no public operation that writes a saved run today.

## Backend evidence and open gates

| Backend | In-memory test | Still to prove |
| --- | --- | --- |
| Linux QEMU/KVM x86_64 | `just conformance qemu pause` checks a silent guest during pause and delivery of queued input after resume. Other cases cover reset, quit and full-disk pauses. | Guest sleep followed by save, VMM exit, restore and wake through Berth. |
| Linux QEMU/KVM ARM64 | ARM lowering tests and emulated boot tests only. | Repeat lifecycle tests on real ARM64 KVM. |
| macOS QEMU/HVF | The supervised guest held queued input, survived daemon reattachment while paused, and resumed the same boot and ABI. | Verify actual guest wake and a working inner KVM guest after restore. |
| macOS VZ | Eight pause cycles, queued input, daemon reattachment and shutdown while paused. Legacy plans reject pause. | Investigate VZ error 11 and require a complete machine-state round trip. |

On Linux x86_64, the RC2 daemon reattached to a running RC1 proxy and
refused both guarded operations until a stop and start. With the new
proxy, a Debian guest kept its boot ID and RAM marker across a public
pause, daemon restart and resume. A full VM restart kept the disk marker
and replaced the boot ID and RAM. On ferrum, both packaged backends ran
a fresh inner KVM workload after in-memory resume. The failure with nested
HVF above occurred after restoring memory from a file.

## Cross-cutting acceptance tests

- **Transitions** — Test repeated requests, stale VM versions, timeouts, races
  with natural exit, canceled waits and interrupted operations. An acknowledged
  request and observed completion are separate events.
- **Faults** — Distinguish operator pause, guest sleep, disk full, other I/O
  faults, guest panic, watchdog, VMM failure and host memory pressure. Retry a
  disk-full pause only after space returns. Never undo a user pause on a timer.
- **Recovery** — Reattach after a daemon restart, preserving paused state and
  stop deadlines. Keep control loss visible as unknown. A missing heartbeat
  cannot authorize a second owner. Verify stale event rejection after restart.
- **Host lifecycle** — Exercise ordered autostart, deliberate manual stop,
  graceful host shutdown, crashes, upgrades, logouts, host sleep and wake.
  A per-user LaunchAgent depends on its user session. Test bounded restart
  retries and a maintenance drain with no automatic restart on the old node.
- **Storage and fleet** — Verify durable disks and EFI, single-owner fencing,
  post-restore clocks, reconnecting console and agent, network policy, ports
  and reservations. A saved image is pinned to a compatible runtime. Moving a
  stopped disk does not imply that a saved VM can move between backends.
- **Access** — Authorize and audit every transition. Treat saved memory as
  secret material. Test explicit deletion protection, delegated rights, stale
  credentials and operations requested by a guest itself.
