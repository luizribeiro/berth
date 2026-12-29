# Compare RC2 backends

For a first Debian VM with SSH, use [Linux QEMU/KVM or Mac VZ](guide/start.md).
On [Apple silicon](macos.md), choose VZ for direct kernel boot or guest
agent access. Choose QEMU/HVF for an offline guest that needs QEMU boot
order or hardware reset. Both Mac backends can run on one node.

The Linux column covers x86_64 KVM. Linux ARM64 has lowering and emulated
boot tests. Physical ARM64 KVM remains unverified. The Mac columns cover
ARM64 Linux guests on ferrum. **Lab** means a prepared guest or special
configuration was required. **Unavailable** means Roost does not offer the
workflow in this configuration. An unverified result still needs a test.
Mac image handling requires Darwin 27 and a successful worker probe.

## Boot and guest access

| Workflow | Linux QEMU/KVM | macOS VZ | macOS QEMU/HVF |
| --- | --- | --- | --- |
| First shell | Pull Debian, create a VM, use `vm ssh` | Same workflow with ARM64 Debian | Supply a populated EFI disk and use its console |
| [Pull](guide/start.md) or [import Debian](guide/mac-debian.md#import-a-local-file-with-qemuhvf) with the standard package | Verified pull and local import | Owner HTTPS pull on ARM64 | Local import on ARM64 |
| Keep files after a cold restart | Debian system disk | Lab Alpine and Debian EFI disks | Switched Alpine disk and Debian EFI disk |
| Boot firmware | UEFI, persistent variables, boot order | UEFI with persistent variables or direct Linux kernel | UEFI, persistent variables, boot order |
| Cloud-init | Standard cloud images | Debian NoCloud on EFI | Debian NoCloud on EFI |
| Install the agent automatically | Supported distributions | Standard bundle, supported ARM64 Linux cloud images | Unavailable |
| Run guest commands or copy files | Agent `exec` and `cp` | Agent `exec`, ordinary distro file copy unverified | No agent channel |
| Connect to a guest service | Agent TCP or a forwarded port | Agent TCP over vsock, even offline | Unavailable |
| SSH from the CLI | Agent TCP or SSH forward | Agent TCP | No agent or SSH forward |
| Console and boot log | Serial | Serial | Serial |
| Networking | Disconnected, restricted reach or full access, port forwards | Disconnected or one unrestricted NAT interface, no forwards | Disconnected only |

The [Debian tests](experiments/macos-rc2.md#debian-cloud-image-on-efi)
used the same ARM64 image and `arm64-linux-v1` on both Mac backends. The
worker runs on the node. The two columns record the combinations tested.
The guest stayed offline and the host checked the boot log. A separate VZ
test used a manually installed ARM64 guest agent for offline SSH.

The [Alpine installer](experiments/macos-lab.md#install-a-persistent-alpine-guest)
wrote an image to a blank volume from inside a disposable VZ guest. An
independent clone booted on both Mac backends. The lab removes its VMs.
The [NoCloud test](experiments/macos-cloud-init.md) ran cloud-init 26.2.1
on both backends with a test init.
The [TCP test](experiments/macos-lab.md#test-agent-tcp-access) used a
guest with an agent already installed. Enabling VZ NAT grants access to
the host and LAN. Keep the guest disconnected if it needs restricted reach.

## Storage and portability

| Workflow | Linux QEMU/KVM | macOS VZ | macOS QEMU/HVF |
| --- | --- | --- | --- |
| Attach a writable disk | Raw or managed qcow2 overlay | Independent raw volume | Independent raw volume |
| Copy a volume | Linux reflink when available | APFS clone when available | APFS clone when available |
| Grow a disk | Live growth where offered | Stop first, then grow the raw disk | Stop first, then grow the raw disk |
| Convert named images with the standard package | Raw and compatible qcow2 | Unverified | Unverified |
| Expand qcow2 to a raw boot disk | Uses a qcow2 overlay instead | Debian EFI | Debian EFI |
| Roll back a stopped disk and EFI snapshot | Tested with Debian | Tested on APFS | Tested on APFS |
| Encrypted backup | Stopped or `--stop` | Stop first, owned raw EFI disks, `--same-disk` | Stop first, owned raw EFI disks, `--same-disk` |
| Restore | New VM or eligible stopped target | Same node and fleet, `--as`, matching VZ firmware | Same node and fleet, `--as`, matching QEMU firmware |
| Change backend on the same node | No second production backend | Lab switch to HVF | Lab switch to VZ |
| Move a stopped VM | Compatible KVM nodes | Lab portable EFI transfer to HVF | Lab portable EFI transfer to VZ |

Check the [requirements](guide/portability.md#change-the-backend) before a
[Mac switch](rc2.md#testing-a-stopped-switch)
or [cross-backend move](experiments/macos-rc2.md#signed-stopped-moves).
Stop the VM, preview the operation and check for `EFI/BOOT/BOOTAA64.EFI`.
The required `--reset-efi` discards custom firmware state. The transfer
tests used two isolated instances on one Mac. Direct kernel guests, exact
VZ moves and x86_64 to ARM64 moves are outside this path. Check
[storage requirements](storage-portability.md) and the
[Mac backup restrictions](backups.md#back-up-a-mac-hosted-linux-guest)
before choosing disks.

## Operations and monitoring

| Workflow | Linux QEMU/KVM | macOS VZ | macOS QEMU/HVF |
| --- | --- | --- | --- |
| Stop, start, restart, reattach after daemon restart | Yes | Yes | Yes |
| Pause and resume in memory | Yes | Yes | Yes |
| Hardware reset | Yes | Unavailable | Yes |
| Nested virtualization | Probe the host CPU and KVM | Lab inner KVM workload passed | Lab inner KVM passed with boot menu workarounds |
| CPU scheduling weight | Yes | Unavailable | Unavailable |
| Supervision | systemd user or system, NixOS | launchd login user, nix-darwin | launchd login user, nix-darwin |
| Start VMs at host boot | System mode | Unavailable | Unavailable |
| Fleet management and permissions | Signed fleet and scoped roles | Same, user node | Same, user node |
| Roostop host usage | CPU, memory, network, disk | CPU, memory, network | CPU, memory, network |
| Roostop VM usage | Cgroup CPU, memory and optional disk I/O | Unavailable, helper usage excludes the VM | CPU, memory and disk I/O when QEMU ownership is verified |
| Guest process list | Supporting agent and explicit permission | Lab process list with a preinstalled agent | No agent channel |

Linux reports VM cgroup charges, including cached memory. HVF reports
the verified QEMU process and its resident memory. Linux calculates used
host memory by subtracting available memory from the total. Darwin
subtracts free memory, so inactive caches count as used.

The dashboard reports allocation separately from measurements. A missing
counter means unknown. Host measurements require `node.read`. VM visibility
depends on the caller's rights and project. Process names require
`vm.process.read` and a [supporting agent](guest-agent.md). Check the
[lifecycle guide](vm-lifecycle.md) before relying on pause or nesting.
Pause and resume require proxy protocol 2.1 or later. Process inspection
requires 2.2 or later. Changing backends requires nesting off. Saving RAM to disk and live migration
remain experimental. macOS guests are deferred.

## Check a particular VM

Run these in the intended fleet or local instance. Replace `web` with the VM name.

```sh
roost node capabilities
roost storage capabilities
roost vm compatibility web
```

Offers depend on hardware, configured helpers and the current runtime.
Use `--backend` for a requirement or `--prefer-backend` for a preference.
Changing backend order leaves existing VM pins intact. Compare the
[integration checkpoint](rc2.md#integrated-dogfood-checkpoint) with
[the Apple Silicon hardware log](experiments/macos-rc2.md) for test evidence.

## Resolved in the integration tree

| Decision | Implementation and regression coverage |
| --- | --- |
| Can this disk boot? | QEMU/HVF declines overlays and live growth. Its runner checks independent raw volumes. KVM retains its own disk features. On a Mac, a VM from an image gets a complete raw disk and can boot without the source image. |
| Who owns a stopped VM? | Darwin host effects check directory ownership and locks for guest and archive jobs. Keep launch fences, the QEMU child's inherited lock and the Swift machine identifier lock. Tests cover replaced paths, active workers and stale owners. |
| Which stop policy applies? | Both Mac runners read the shared stop policy, including overrides and changes made after launch. All four [escalation tests](experiments/macos-rc2.md#rust-guest-suite) passed. |
| Which resources does Nix manage? | NixOS and nix-darwin share schema options, manifest rendering and pruning. The user agent checks the instance and configured manifest. [Convergence tests](experiments/macos-rc2.md#user-configuration-and-convergence) include mismatched manifests and unmanaged mutations. |
| What can move or be backed up? | Portable transfers require the worker and launch fencing. Mac backups require both the key and disk workers. Restore checks the [signed firmware layout](experiments/macos-rc2.md#signed-layout-verification) before accepting the key. A switch or portable move requires explicit EFI reset. Exact VZ moves remain unavailable. |
| How are backends selected? | The ordered parser is shared by the daemon and user supervisor. Existing VM pins survive preference changes. Both orders were exercised on ferrum. |
| Which firmware size is valid? | `roost-types` supplies the x86 OVMF, ARM pflash and VZ variable sizes. Launchers check actual descriptors and Swift validates its generated template. Older readers reject the reserved ARM firmware names. |
| Which disposable jobs can tests stop? | [Shared Mac helpers](../crates/tests/e2e/tests/macos/lab.rs) check the loaded path and instance before signaling. `just test-macos-helpers` exercises mismatches and cleanup. Local switches compare file identity and cross-node moves compare disk digests. |

## Remaining checks

* **Shutdown deadlines.** On the final packages, repeat the tests with a slow or unresponsive guest on both
  Mac runners with an explicit grace override and a changed default.
  Verify the total wait through escalation and the recorded stop step.
* **Image admission.** Check `disk.materialize` on the backend and
  `storage.materialize` on the pool. Recheck capacity and ownership when
  allocating. Qualify the image URL policy for
  delegated callers on Darwin. On release builds, verify SSH on a fresh
  guest using the [first VM guide](guide/start.md) and check the
  [`proof` VM's boot log](guide/mac-debian.md) separately.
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
