# Shared behavior across RC2 hosts

Two independent reviews compared the Linux integration at `786257216` and the
[Mac runtime at `bc43f2d`](../macos/duplication.md). These findings track
places where the same VM could get two different answers. A proposed change
is pending until the corresponding tests pass on the integrated source.

## Fix before relying on the feature

| Decision | Drift found | Shared implementation and regression test |
| --- | --- | --- |
| Can this disk boot? | The QEMU HVF offer included overlays. Its proxy accepts only independent raw volumes. | Derive the offer from the runner's supported resource types. Require refusal before allocation. Keep KVM overlay coverage. |
| Who owns a stopped VM? | VZ, HVF, the archive worker and launchd used different directory opens and owner checks. | Share checked opens and lock rules in Darwin host effects. Test replaced directories and active workers. Preserve an inherited QEMU lock and a VZ machine identity lock separately. |
| Which shutdown grace applies? | VZ consults the current stop policy. HVF can use the outdated launch value. | Resolve stop requests and grace once through host effects. Test policy changes on a running guest, an explicit override and failed starts on both runners. |
| Which resources does the module own? | Only NixOS generated the manifest. The daemon UID in user mode also has different authority from the Linux service account. | Share node settings, schema options, manifest rendering, pruning and manager arguments. Verify equal manifests and rejection of stale generations. Test removal with default and explicit protection. |
| What can a host transfer? | The source and receiver inferred archive readiness from configured hypervisors. | Check the actual worker, boot fencing and disk format at both ends. Exercise interruption in each direction. Preserve separate requirements for backups, exact moves and fresh EFI. |

## Additional consolidation candidates

| Area | Next change | Keep separate |
| --- | --- | --- |
| Backend configuration | Replace the hand-listed CSV combinations in `user_session.rs` and `launchd.rs` with one ordered parser shared with `berthd`. Check common bundle files and probe optional programs per enabled backend. | An explicit invalid selection must fail. An unselected backend must not be required to start the selected one. |
| Firmware | Share ARM virt flash and VZ EFI variable sizes across the ABI, host file creation and proxy checks. | Check actual template headers in Swift and actual descriptor sizes in each launcher. |
| QEMU drive bindings | Make the lowerer and proxy use one typed block device description. Test altered backing references, access mode and size. | Resolve descriptors on each platform and independently compare the opened resources with the pinned plan. |
| Image admission | Report `DiskMaterialize` from the inspector's availability, as pool admission does, rather than inferring it from the OS. | Recheck the target pool, quota and space at execution. |
| VZ helper protocol | Share fixtures for ready messages, pause and resume, failure reporting and the guest API port across Swift and Rust. | Keep framework validation on the Swift side. Keep the independently authenticated guest protocol. |
| Test harnesses | Share disposable launchd setup, exact plist ownership checks, cleanup and marker parsing. Use common lifecycle assertions across hosts. | Compare inode identity for a local switch and content digests across a transfer. Never stop a job based only on a matching prefix. |

## Review rule

A single policy decision can still require several enforcement points.
A successful placement check is insufficient at boot after a restart.
Privileges, fences, descriptors and identity must be checked at the point of
use. Share the decision and test vectors while retaining these checks.
