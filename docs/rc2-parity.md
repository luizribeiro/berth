# Shared behavior across RC2 hosts

The Linux review at `786257216` and the Mac review at `bc43f2d` identified
places where the same VM could get different answers. This page tracks
those findings together. See [the integration checkpoint](rc2.md#integrated-dogfood-checkpoint)
and [ferrum test results](experiments/macos-rc2.md) for the builds exercised.

## Resolved in the integration tree

| Decision | Implementation and regression coverage |
| --- | --- |
| Can this disk boot? | QEMU/HVF declines overlays and growth. Its runner checks independent raw volumes. KVM retains its own disk features. The portable profile can use a complete raw disk without the source image. |
| Who owns a stopped VM? | Darwin host effects check directory ownership and locks for guest and archive jobs. Keep launch fences, the QEMU child's inherited lock and the Swift machine identifier lock. Tests cover replaced paths, active workers and stale owners. |
| Which stop policy applies? | Both Mac runners read the shared stop policy, including overrides and changes made after launch. Deadline enforcement during escalation is a separate check below. |
| Which resources does Nix manage? | NixOS and nix-darwin share schema options, manifest rendering and pruning. The user agent checks the instance and configured manifest. [Convergence tests](experiments/macos-rc2.md#user-configuration-and-convergence) include mismatched manifests and unmanaged mutations. |
| What can move or be backed up? | Portable transfers require the worker and launch fencing. Mac backups require both the key and disk workers. Restore checks the [signed firmware layout](experiments/macos-rc2.md#signed-layout-verification) before accepting the key. A switch or portable move requires explicit EFI reset. Exact VZ moves remain unavailable. |
| How are backends selected? | The ordered parser is shared by the daemon and user supervisor. Existing VM pins survive preference changes. Both orders were exercised on ferrum. |
| Which firmware size is valid? | `berth-types` supplies the x86 OVMF, ARM pflash and VZ variable sizes. Launchers check actual descriptors and Swift validates its generated template. Older readers reject the reserved ARM firmware names. |
| Which disposable jobs can tests stop? | [Shared Mac helpers](../scripts/macos/macos_test.py) check the loaded path and instance before signaling. [Regression tests](../scripts/macos/test-helpers) exercise mismatches and cleanup. Local switches compare file identity and cross-node moves compare disk digests. |

## Remaining checks

* **Shutdown deadlines.** Exercise a slow or unresponsive guest on both
  Mac runners with an explicit grace override and a changed default.
  Verify the total wait through escalation and the recorded stop step.
* **Image admission.** The node derives `disk.materialize` from a usable
  Linux backend. The pool checks its inspector separately. Report actual
  inspector availability consistently and recheck capacity and ownership
  when allocating. Keep Darwin import disabled until containment is verified.
* **QEMU bindings.** Share a typed block description between lowering and
  proxy validation. Retain independent checks of descriptor identity, access
  mode, length and backing references after opening the resources.
* **VZ protocol.** Exercise shared Swift and Rust fixtures for readiness,
  pause, resume, failures and the guest API port. Keep framework validation
  and guest authentication at their respective boundaries.
* **Hardware.** Verify a physical mixed fleet and a real nix-darwin GUI
  login. The [signed move tests](experiments/macos-rc2.md#signed-stopped-moves)
  ran on two isolated instances of one Mac.

A placement decision can become stale. Recheck permissions, ownership,
fences and the actual disks at boot and recovery.
