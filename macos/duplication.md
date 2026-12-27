# RC2 Mac duplication audit

This is a source review at `bc43f2d` on `rc/macos-host`, including Linux
`786257216`. It also covers the pending APFS restore test and
`scripts/test-macos-move`. The audit excludes module declarations.
The rankings reflect the consequences of disagreement. Test suggestions
below are acceptance criteria for future changes.

**Review status.** A separate Mac reviewer checked all six findings
against the source at `bc43f2d` and found no blockers in this report.
The runtime observations in [the test log](RC2.md) are separate from
this audit.

## 1. HVF offers a disk format its runner refuses

**High. Shared QEMU owner and Mac runner owner.** In
`crates/backends/qemu/src/lower.rs`, `Accelerator::Hvf.caps` includes
`DiskOverlay`. `Argv::disks` emits image resources and backing references.
In `crates/bin/vmm-proxy/src/hvf.rs`, `validate_bindings` reconstructs
the block JSON and only accepts raw volume nodes. `spawn` has no image
descriptor case and `volume` also requires raw storage. An overlay can
therefore satisfy this advertised capability and still fail at launch.
The separate portable transfer guard rejects overlays correctly.

Withdraw the HVF capability until the descriptor path can validate and
open a managed base and its overlay. Keep the QEMU argument schema in
the backend. Have the proxy compare decoded bindings with pinned
resources, then independently enforce ownership, access and backing
identity on open. Test a managed overlay, a substituted base, a changed
write flag and a raw disk from offer selection through actual launch.

## 2. Guest and archive ownership checks differ

**High. Mac host effects and proxy owners.** Four paths inspect the VM
directory lock. `vz::run` uses `File::open` after runtime preparation.
`hvf::run_until` uses a no-follow directory open and checks the UID.
`crates/bin/archive/src/darwin.rs` also rejects group or other write
permission. `crates/platform/hostfx/src/launchd.rs` uses `locked` to
classify an owner that may outlive its job. The review found inconsistent
validation. It did not establish that two starts could succeed.

Put the checked directory and identity-file opens in Darwin host effects.
Distinguish acquiring ownership from observing it. Preserve the start
lock, move fence, archive hold-down, QEMU child inheritance and Swift
machine-ID lock at their existing process boundaries. Run both boot
paths, the archive and orphan detection against replaced directories,
linked identity files, active workers and retired generations.

## 3. Stop policy depends on the selected runner

**High. Mac proxy owner.** Both `crates/bin/vmm-proxy/src/vz.rs` and
`hvf.rs` implement start records, failure records and stop escalation.
Their two `now` functions are identical. The same 14-line error path
records a failed run in both (`vz.rs:86–99` and `hvf.rs:97–110`).
`vz::wait` uses `hostfx::stop_of_run`, which reads the latest grace
and retains the running generation's controls. `hvf::stop_child` defaults
to the original launch's grace. With no explicit stop override, an
updated grace can be ignored by HVF.

Use the same stop policy lookup and explicit override in both. Share
record construction and time conversion. Keep QMP requests and Swift
signals separate. Test a grace change during a run, zero grace, a forced
stop, bring-up failure and preservation of the first exit record.

## 4. Backup and move readiness use different evidence

**Medium. Node and Mac storage owners.** `crates/daemon/node/src/platform.rs`
uses `lacks_archive` to classify backends, then `transfer_blocker`
checks runtime readiness, explicit switching and independent disks.
`backups.rs::check_backup_support` reports a missing `syncfs` guarantee
even though the new `crates/daemon/backup/src/tree/darwin.rs` implements
APFS file and directory flushes. Two executable locations matter.
`Vz::archive_worker` finds the disk worker beside the pinned proxy.
`crates/platform/host/src/encrypt.rs` locates the key worker beside the
running daemon. A split package can supply only one.

Keep separate decisions for a portable move, an exact move and a backup.
Share the underlying runtime facts. Give accurate blockers for missing
workers, unsupported storage and unpreserved VZ identity. Test a missing
worker at either location and a fresh restore with disks and EFI. An
exact VZ move must also preserve the opaque platform identifier.

## 5. Firmware sizes are repeated across three layers

**Medium. Backend and host effects owners.** The ARM QEMU firmware ABI,
`hostfx/src/bundle.rs` and `vmm-proxy/src/hvf.rs` contain six production
uses of the 64 MiB flash size across code, variables, block JSON and
descriptor checks. VZ's 128 KiB size appears in both `VzPlan::abi` and
`hostfx/src/storage.rs`. Swift's `efiLoader` checks a framework-generated
template, including its header. A changed SDK layout could disagree
with the advertised ABI.

Describe sizes once per machine ABI in a dependency both sides already
use, or check both against a common fixture. Keep the template and
opened-descriptor checks. Exercise wrong-sized firmware and a preserved
guest-written EFI variable after an ordinary restart.

## 6. Disposable launchd tests have four cleanup paths

**Medium. Mac test owner.** The four `scripts/test-macos-*` programs
each handle launchd cleanup. The move harness checks the job's actual
plist path and environment. The node and switch harnesses validate a
private plist and label. Fleet cleanup checks a prefix and VM suffix.
The switch and move tests separately parse volume records and the
Alpine boot marker.

Extract a test helper that validates the instance, owned file, exact
label and loaded path before any signal. Share fixture parsing, keeping
the local inode assertion and cross-node content digest distinct. Test
a mismatched plist with a stub launchctl and require zero signals.

## Deliberate checks to retain

The archive and HVF children each set and verify both core limits at
zero. A common Darwin helper could own the small syscall sequence.
Each isolated child must still enforce it before handling protected
data. Keep the parent limit unchanged. Similarly, a placement check
cannot replace a boot-time fence or validation of an already open file.
Avoid adding crate dependencies solely to remove repeated checks.
