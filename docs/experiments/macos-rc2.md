# Apple Silicon RC2 hardware log

Read the [Mac user guide](../macos.md) for setup and the
[guest lab](macos-lab.md) to reproduce these checks. Results apply to
the revisions and inputs listed here. Early entries include restrictions
that changed in later builds. The [current Rust cases](../../crates/tests/e2e/tests/macos/)
cover scenarios from this log. A historical result applies only to
the named build and test harness.

* [Switches](#switching-evidence) and [signed stopped moves](#signed-stopped-moves)
* [Debian image pull, import and EFI boot](#debian-cloud-image-on-efi)
* [Backup and restore](#encrypted-backup-and-restore-as) and [signed firmware layouts](#signed-layout-verification)
* [Power and memory](#guest-lifecycle-and-memory) and [nested ARM64](#nested-arm64)
* [Declarative configuration](#user-configuration-and-convergence), [private packages](#private-distribution-on-ferrum) and [open gates](#interfaces-and-remaining-gates)

The EFI and HVF work starts at `294fdb0` on `rc/macos-host`. The integration branch
uses 0.1.0-rc.2 for compatibility testing.

## Rust guest suite

At `e7bcf59ce` on ferrum (macOS 27.0.1), 40 of the 43 stock `macos`
cases ran and passed on the first attempt. The three `pause::old_proxy_`
cases needed a Roost-compatible protocol 2.0 proxy that was unavailable.
All six separate Darwin proxy guest tests passed, including refusal to
pause a legacy VZ launch plan with the current proxy.

The [shared lifecycle checks](../../crates/tests/checks/src/lifecycle.rs) passed on
direct VZ, VZ EFI and QEMU 11.1.2 with HVF and EFI. A command queued
while paused produced its reply after resume with the same Linux boot ID
and RAM marker. Restart changed the incarnation and preserved the guest
ABI. All three configurations also ran nested KVM. The move tests used
two isolated nodes on this Mac. The shared offline contract test on
Darwin reproduced the [capability table](../guide/backend-support.md).

On ferrum the first integrated end-to-end run at `6fb2fdbee` passed
41 of 42 cases. The Alpine clone booted in both backend orders. VZ and
HVF each restored encrypted backups and disk plus EFI snapshots. Offline cloud-init, pause and resume,
nested KVM and all four shutdown escalation cases passed. The signed
stopped moves used two isolated instances on this Mac. No test jobs or
scratch directories remained.

The pending switch case held the VM lock so the daemon would return the
operation ID after its 30-second wait. The CLI's request timed out first,
even with `--timeout 50s`. The corrected client at `2f3f59fc8` passed the
checked-in case with `--timeout 50s`. A separate run without that flag
also passed. Each run took about 38 seconds and verified recovery after restarting the daemon. A shorter
deadline can still leave the outcome unknown. Inspect the VM before
retrying a change.

Use [the guest lab](macos-lab.md#run-the-end-to-end-tests) for fixtures
and selectors. The [portable tests](../../crates/tests/e2e/tests/macos/lab/tests.rs)
use synthetic launchd records. They check ownership and cleanup without
requiring an Apple Silicon host.

## Architecture review

A user instance has one bundle and one state directory. The configured
backend order controls new placement. An applied launch owns its runtime
and backend. A restart, daemon crash or changed preference must keep the VM
on that backend or explain why it cannot run. A launchd job runs the node.
A separate job runs each proxy, which owns the VMM and its control sockets.

* VZ supports a node-provided ARM64 kernel and initramfs. EFI needs a distinct
  machine ABI and persistent variables. Use a Roost NVRAM volume for the latter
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
| Standalone EFI | One boot disk alternated QEMU/HVF, VZ, QEMU/HVF and read-only VZ. Raw and qcow2 both passed. Eight Linux boots reported EFI, serial `ROOST-EFI-ARM64` and new kernel boot IDs. The guests exchanged a file on the EFI partition. The root was a BusyBox initramfs. |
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
| `3dc420c` | VZ lowering passed 4 tests. Proxy passed 78 tests plus two real Linux guest tests. Roost created a 128 KiB variable store, booted the read-only EFI disk twice, persisted guest variables and data and refused missing or corrupt stores. The signed fleet placed direct Linux on VZ and explicit boot order on the fake node. Both rejected x86_64 and incompatible moves. |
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
| `a99c92b` | The [Nix module](../nix-darwin.md) check passed offline. nix-darwin 26.05 evaluated a user plist that passed plutil. No activation. A local cached-toolchain build signed all four executables. The unmodified offline package plan needed 2,288 derivations and was not built. |
| `43cf900` | The Alpine switch harness passed both orders with compatibility checks, explicit resets, operation replay, unchanged raw volume, new firmware volume and cleanup. |
| `b364350` | All three move and archive fence tests passed. They cover stale operations, retirement, release, lingering VMM locks and direct entry to VZ, HVF and the HVF child. HVF booted twice with the checks. |
| `98c9b0b` | 105 host effects and 11 archive tests passed. The separate launchd test read and restored encrypted raw data without an applied launch. A waiting worker was replaced after simulated daemon loss. A concurrent move and opposite archive job were refused. |
| `41a15b9` | 35 backup tests passed on APFS using F_FULLFSYNC on files and directories. Linux test targets cross-checked locally. The node gate stays separate. |
| `35cb2ef` | Four networkless EFI boots with the Nix-built helper verified the DMI identity, firmware variable and disk serial independently. |
| `0041311` | The [private datagram experiment](macos-network.md) booted a VZ guest with DHCP and a loopback TCP forward. Restricted libslirp dropped UDP replies. Production forwarding remains gated. |
| `fb3b83a` | The cached Nix node and signed helper enrolled in a private loopback fleet. Signed host platform, VZ guest boot, placement and incompatible moves passed. |
| `42780db`, `bc43f2d` | Integrated `786257216`. Only Darwin launchd user effects with a pinned executable archive worker accept portable transfers. All 37 host tests passed. Removing the worker blocked a move before reservations or fencing. |
| `a541a9f` | The real backup service and launchd workers restored encrypted APFS disk and EFI data to fresh VM volumes under the same macOS user. The test compared two full disks and distinct markers after overwriting the source. |
| `c29bf44` | Both signed two-node round trips and both receiver interruption cases passed. See below. |
| `4310c73` | The Mac review identified six places where paths could disagree. See the [consolidated parity audit](../rc2-parity.md). |
| `60d68a5`, `08990a4` | Shared Darwin startup leases passed the host, proxy and archive tests. The fenced, interrupted VZ → HVF → VZ move retained serial `AVR3TSV4EJXWOXAZ`. The shared fixture checks verify launchd labels, paths and environment before cleanup. |
| `7741adb` | Merged `572e8bd88`. Real nix-darwin evaluation generated exactly two user agents. HVF offers independent raw disks only. |
| `f72096a`, `3d1291a` | The signed VZ helper and the VZ lowerer require a positive host probe and explicit nesting. Nine lowering tests passed, including legacy pins and readback. |
| `02ebafe` | Shared Darwin stop-policy and exit handling passed 90 proxy tests and six real guests. HVF honored a changed grace period and an explicit stop override. |
| `2bf2dea` | The [NoCloud fixture](macos-cloud-init.md) ran cloud-init 26.2.1 twice without a NIC. The read-only seed supplied the instance ID, hostname and user data. The second boot recovered the previous marker. |
| `62157e5`, `739fbb8`, `4f4a218` | Merged scoped convergence, HVF EL2, backend selection and firmware constants through `cc39b2ec2`. VZ 9, QEMU 63, host 39, host effects 114 and proxy 90 tests passed. Both backend orders passed real launchd tests. |
| `fc39bfd`, `272b7e2`, `c929d14` | Ten isolated helper tests passed. Two-CPU VZ and HVF guests retained RAM across pause and daemon reconnection. Guest reboot and Roost restart had distinct outcomes below. |
| `b6d7fb2` | Stopped APFS snapshot rollback on each backend restored the exact SHA-256 of the 1 GiB disk and the EFI store, including guest data and variables. The VM identity and serial survived. Running snapshot and restore requests were refused. |
| `c016877` | [Nested KVM](macos-nested.md) passed through Roost on direct VZ, EFI VZ and EFI HVF with the generated inputs. The signed fleet placed or refused the request according to the helper's actual offer. |
| `ac554d8`, `acddb81` | Local memory save probes distinguish a VZ save failure from a working non-nested HVF file restore. Neither is a managed save command. |
| `bd13e21` | Networkless VZ with the Linux agent passed three independent TCP echoes over vsock through `vm connect`. The guest's port restriction subsequently refused the port with exit 126. |
| `6719ab0`, `3199ea4` | Merged `fd8f85479`. The unmodified Nix client and node distribution builds passed the Mac signature and version checks. A subsequent Nix helper build enabled nesting on SDK 27 and retained a macOS 13 deployment target. |
| `e426939`, `72e4d26` | Mac backup checks require two executable helper paths. Mismatched EFI sizes fail before any target truncation. The later signed layout guard extends the checks to Linux. |
| `31284f8` | The reviewed Mac backup route passed both encrypted restore-as round trips and refused mismatched EFI, missing helpers, live backup and restore-over. |
| `423d7bc` | Merged `ea82a2281`. All 43 node link tests passed on Darwin. A live VZ run with a 2.0 proxy refused both new CLI commands and remained responsive. |
| `c779eea`, `85d5118` | Direct VZ, EFI VZ and EFI HVF passed public pause and resume, plus six refusals with a 2.0 proxy. Two signed fleet runs paused and resumed through a different node. |
| `6b8d1f1` | Both EFI engines passed two offline NoCloud boots with a read-only seed, stable VM ID, independent boot incarnations and a persisted marker. |
| `41e5de0` | Twenty-four inner KVM runs passed. Each of two guest CPUs ran an inner vCPU before and after user pause on two boots of all three guest configurations. |
| `7d4996c`, `ed2f841` | Merged `4e1a3d6be`. All 83 link, agent and capability checks passed. A deliberately delayed launchd runner demonstrated the initial observation window. |
| `c9782f5`, `d29a3c2` | On each mixed node, the implicit and explicit wrong backend failed before VM creation. An explicit matching choice restored and booted while the wrong one was still first. |
| `4d6b2a3`, `316a863` | Complete portable image disks now pass the Mac guard. Pending, attached and overlay cases fail. Merged `148f22837`. All 41 node library and backup tests passed. |
| `0249ad0` | The CLI-only volume installation and clone test booted Alpine in both orders. An additional 97 MiB EFI guest exercised attachment refusal and encrypted restore-as on both engines. |
| `db45b6f`, `1caaf9e` | Merged `d0c411fd4`, rebuilt both workers and checked the exact signed firmware layouts via `backup open`. Both guest readbacks passed. |
| `4c43cc9` | Merged the backup and lifecycle instructions from `4b9062b43`. |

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

The [trusted guest installer](macos-lab.md#install-a-persistent-alpine-guest) used
`roost volume set` and an isolated direct-boot VZ installer to verify a
zero-filled 1 GiB block device and write the 256 MiB Alpine fixture. The
guest checked the same SHA-256 before and after the write. The host used
Roost to attach the disk to a portable EFI VM, clone the VM and delete the
source VM and volume. The clone retained serial `YMPQKESXU3GPQNVX`
for VZ → HVF → VZ and `LUO4C7BIPMVMSQ2W` for the other order.
Each of the six Alpine boots read the expected prior value. This route
exercises normal volume commands. The Darwin image inspector stays off.

## Signed stopped moves

Two isolated launchd user instances on ferrum exchanged a stopped Alpine
guest over signed loopback transport. No physical Linux peer was involved.
HVF → VZ → HVF preserved serial `3CEOZAV4JPZSUFE4`. VZ → HVF → VZ kept
`CVWONJUSLPBALBUG`. Each transfer required deliberate backend selection
and an EFI reset. The test compared the full disk SHA-256 at both ends before
the next boot. Each guest read the prior marker and committed a new one.
The retired source rejected a direct runner invocation. Repeating the
completed request returned the same result without changing storage.

The interruption tests stopped only the receiving daemon while a new
variable store was staged under the VM lock. The source stayed fenced
after launchd restarted the receiver. Retrying the same operation succeeded
in both directions. A transient lock was retried only while the original
transfer still held it.

| Receiver on return | Operation | Disk serial |
| --- | --- | --- |
| VZ | `01a2b685-f2ce-7728-9549-70860b6a8081` | `NGJCEHIYXYFL2MJV` |
| HVF | `01a2b686-29d2-7f15-ba84-be7d5c7e64e6` | `6DPIQQTA7G6P5XYC` |

## Encrypted backup and restore-as

The supported path on Apple Silicon requires both local archive workers,
a stopped, settled ARM64 EFI VM with autostart disabled and its own
whole raw disks, and a private APFS backup directory outside the state,
pool and runtime trees. The tested CLI creates a new VM with `--as`.
The current node must have signed the complete backup in its current
fleet. Restore checks the signed EFI layout and size against the selected
backend and pins the plan before releasing the key. VZ uses `uefi.vz-efi`
at 131,072 bytes. QEMU/HVF uses `uefi.arm-virt-pflash` at 67,108,864 bytes.
Legacy `uefi.vars` identifies x86 OVMF only. Early ARM test backups with
that name are ineligible. There is no implicit reset or conversion.

The initial restore-as tests used the earlier experimental format.
The current signed layout results follow below.

| Original backend | Backup ID | Source serial | Restored serial |
| --- | --- | --- | --- |
| VZ | `01a2b6aa-e3e7-700d-83bf-5ac943857155` | `G26LINSKO5DQASHJ` | `Y2ZPYYZID3FUHICT` |
| HVF | `01a2b6aa-f74d-73fc-b413-b9a810ad641a` | `LLHAYOSYHLEX2TB3` | `IURF4ZN5LGX5D3QN` |

Both [launchd tests](macos-lab.md#test-both-efi-backends) matched the full
SHA-256 of the 1 GiB disk and EFI store before starting the copy. The
new VM had independent volumes, a fresh Roost ID and disk serial, and
a new VZ platform identifier on VZ. Linux read the saved disk marker and
EFI variable. The original remained unchanged. Guest files can still
contain the original system identity and credentials. Keep the restored
guest disconnected until those are safe to reuse or replace.

A missing worker at either location, direct boot, a running VM with
`--stop`, unacknowledged shared storage, `--over` and selecting the other
backend were refused. The tests used disposable keys. Forty backup tests,
one opt-in encrypted APFS test, 21 node backup regressions, 12 archive
tests and the local Linux compile checks passed. The simulated backend
retains restore-over. See the [test instructions](macos-lab.md#test-both-efi-backends).

The installed-guest backup cases install the EFI shell fixture
through a guest and verify that a VM with the attached volume is
ineligible. They back up an independent clone after the original
volume is deleted. Explicit `--backend vz` or `--backend qemu` selected
the matching format on a mixed node without changing its order. VZ
restored `BLP5QOGUQLZHHC7B` as `JZG7256QXASWYX5X` and HVF restored
`KOA7GP4GTEQMMYP4` as `EZCRA5MSSZSFCDUV`. Both restored guests
read the original disk and EFI markers.

An applied `arm64-linux-v1` VM can retain an image reference in its
spec after a transfer or materialization. The backup guard accepts a
complete VM-owned raw disk of known size without a base. The record
tests cover this representation. The installer proof uses a cloned
volume with a blank source. Native Darwin image import remains disabled. We have not tested an
inbound materialized image from a physical Linux node.

### Signed layout verification

On `db45b6f`, the rebuilt worker, proxy, daemon and CLI completed both
guest-installed and pre-seeded restore tests. The latter used the public
`backup open` verification path to check the signed disk and file names.

| Signed layout | Backup ID | Source serial | Restored serial |
| --- | --- | --- | --- |
| `uefi.vz-efi` | `01a2b6c0-e387-7eab-a5bd-06803f3e2716` | `7CJVTHJKHOJZHXQR` | `WG4VIBN25HQ3QG5T` |
| `uefi.arm-virt-pflash` | `01a2b6c1-36ec-78cc-862e-baf58b526466` | `NUNU4FQSEZ7WXYV4` | `NLJLD7FP3JRVZS52` |

Both guests verified the marker with the other backend still first on
the node. With the required Nix tools, offline recovery passed for all
three firmware layouts. The dedicated APFS and launchd worker checks
passed. Focused checks passed for backup core (18), archive (12),
backup service (40), CLI backups (22) and node library and backups (42).

## Guest lifecycle and memory

[The supervised check](macos-lab.md#test-both-efi-backends) uses public
`roost vm pause` and `roost vm resume` on protocol 2.1. Direct VZ,
EFI VZ and EFI HVF returned successful operations followed by a fresh
`vm show` reporting `paused` and then `running`. Desired power stayed
`running`. The paused condition told the user how to resume. Repeated
pause succeeded. Resume while running and either action while stopped
were refused. A paused guest refused graceful stop, snapshot, backup,
exec and connect.

The runner remained loaded while the private daemon went down and up.
A new console replayed the guest's earlier marker while paused. A queued
command returned the random value only after resume. The tests checked
the same runner, incarnation, ABI, disk serial, Linux boot ID, RAM and
persisted data. On the 2.0 proxy, two rejected commands directed the user
to stop and start the guest with the new proxy. The old guest remained
responsive with unchanged identity and RAM.

On direct VZ, EFI VZ and EFI HVF, a Roost restart produced a new incarnation.
A reboot requested inside the guest changed Linux's boot ID, erased a
RAM-only marker and kept the VMM incarnation, ABI and persisted data.
Two CPUs were online. Host boot autostart is refused in this user mode.

A launchd job can become active before its first control observation.
In one delayed start the CLI saw `running` without an incarnation, and on
restart it saw `unknown` with the previous incarnation. The startup test
waits at most 35 seconds for the new ID and checks the matching prior
stop record. Pause and resume still require immediate confirmation.

A separate guest sleep probe found `[s2idle]` as the only memory sleep
choice on the Linux 6.12.49 fixture. A virtual PL031 alarm resumed the
direct-kernel HVF experiment after five seconds. The same direct VZ test
did not resume within 12 seconds. EFI exposed only the EFI RTC, which the
test left alone. QMP reported `wakeup-suspend-support=false`. No result
establishes a general wake source for a sleeping VM. The host stayed awake.

### VZ save blocker

On macOS 27.0.1, SDK 27, all 31 valid Linux configurations tested passed
`validateSaveRestoreSupport()`. Omitting EFI's variable store failed
ordinary configuration validation with `VZErrorDomain` 2. The real save
attempts reached a different failure.

| Standalone device set | Actual save |
| --- | --- |
| Bare direct Linux, no devices | `VZErrorDomain` 11, permission denied |
| Direct Linux with serial only | Same error |
| Direct Linux with serial, disk, read-only seed, entropy and vsock | Same error |
| EFI Linux with those same devices and a writable variable store | Same error |

The ad hoc signed process could create and remove a file at the exact
destination. The test tried private temporary directories on two paths.
No saved state file appeared. The framework returned no underlying cause.
Each console-equipped guest resumed after the failure with its boot ID
and RAM marker intact. This does not identify a particular device,
entitlement or filesystem permission as the cause.

[The repeatable VZ probe](../../scripts/macos/probes/test-vz-save) covers the three serial cases.
It exits 2 for blocked validation or save. It reserves success for a
verified restore in another process.

### HVF file restore experiment

[The standalone HVF probe](../../scripts/macos/probes/test-hvf-save) paused QEMU 11.1.2 through QMP,
wrote a local mode-0600 state file in private scratch, terminated the
original process and restored paused in a new one. It removed the file
before resuming. With nesting off, Linux retained its boot ID, 8 MiB RAM
checksum, nonce, serial and two CPUs. Raw disk and EFI hashes were unchanged.
The guest shut down cleanly.

With EL2 on, the guest retained those markers but failed a fresh inner
KVM run with exit reason 17 (`KVM_EXIT_INTERNAL_ERROR`) and an unsupported
exception. The diagnostic exited 2. Poweroff timed out.
Keep nested memory restoration unsupported. No state stream crossed
the network. Managed save, recovery after interrupted publication,
authenticated memory storage and live migration remain unproven.

## Nested ARM64

With nesting omitted or explicitly off, Linux had no `/dev/kvm`.
With `--nested`, the same inner ARM64 program ran pinned to each
of the two outer guest CPUs. It returned `KVM-PASS arm64 MMIO 42`
on two starts of each VM. The ABI and serial were stable. Test serials
were `M63B34GP3DGCCUQ2` on VZ direct, `EP4HIEQHPUHRQP5J` on VZ EFI
and `M46QBLGDTTL5B3OB` on HVF EFI. The portable profile refused nesting.

On ferrum the stock QEMU EFI disk stalled with EL2 enabled. The tested
[fixture](../../scripts/macos/fixtures/nested/efi-fixture) sets the EDK2 Timeout variable to zero
in a **new blank template** and disables the systemd-boot menu on a
disposable guest disk. Skipping both menus also let an Alpine 3.25.1
ext4 disk boot twice with EL2 and preserve its marker in standalone HVF.
The exact cause of the stall is unknown. The CPU probe alone cannot
promise that arbitrary firmware and bootloaders will work.

## User configuration and convergence

The shared module check and isolated nix-darwin 26.05 evaluation passed.
Two LaunchAgents were generated for a single instance, one for the node
and one for manifest convergence. Both plists passed `plutil`. The
convergence command selected the exact instance, required the configured
manifest and used the Nix manager. The job umask was decimal 63.
Neither the join token nor its file path appeared in a plist or manifest.

Two disposable instances exercised four temporary jobs after `d4ede9c71`.
The login GUI domain was unavailable. The test loaded copies with private
paths and `LimitLoadToSessionType=Background` into the test user's domain.
The two convergence jobs started first and retried after their daemons
started. Each applied only its own project. Replays were unchanged.
The ledger directories were 0700 and files 0600. Crossed manifests,
a writable configured input and an unmanaged mutation were refused.
All four jobs were removed. There was no activation or GUI login test.

The first offline-only distribution plan lacked 18 locked crate archives
and Swift 6.4.2. With public dependency inputs, local builds of
the node and client distribution packages at `6719ab0` passed
`scripts/check-macos-dist` for 0.1.0-rc.2. All five signatures were valid
and only the helper requested virtualization. That revision reported
nesting off. Swift 6.4.2 propagates an SDK newer than the default stdenv
SDK. With `3199ea4`, the Nix helper built against SDK 27 passed the inner
vCPU test. The cached Swift 5.8 fallback refused nesting. Both binaries
targeted macOS 13. Execution on macOS 13 has not been tested.
The stock distribution at `c929d14` passed the foreign-host scan and
signature checks and reported `nested: true` on ferrum.

The `423d7bc` and `c9782f5` distribution builds passed the same scan and
host checks. Using the actual `423d7bc` Nix client, node, archive worker,
proxy and Swift helper, both EFI backends passed pause and resume, nested
KVM execution, stopped snapshot rollback, NoCloud and encrypted backup
and restore. Removing either worker blocked a backup. A fenced,
interrupted move preserved serial `SCFW6HRAOWF3IJU3`. An interrupted
backend switch preserved `NRN3HVYLVRBPFWFQ`. Both tests recovered and
completed the return trip. The Darwin module fixture evaluated at
`316a863` without activation.

## Private distribution on ferrum

Keep each agreed full commit under `$HOME/roost-rc2/packages/<full-commit-id>`.
The owner-only directory holds the `client`, `node`, `scan` and
`module-check` Nix output links, the selected revision, build logs and
signature evidence. Build from the pinned local Git revision with no
remote builders, upload hooks or activation. The
[package procedure](macos-lab.md#check-the-private-packages-on-ferrum)
verifies the scan paths, code signatures, versions and runtime probe.
The package links cover Roost. Guest disks, guest keys, ARM firmware
and QEMU are separate inputs. The test evidence is specific to ferrum
and does not establish macOS 13 runtime behavior or GUI session startup.

## Guest-visible identity

Linux EFI exposes the VZ identifier through the DMI `product_uuid` and
`product_serial` files. Both survived restart and a copy of the opaque
`vz-machine-id` file. A fresh file changed both, with the disk serial and
EFI variable unchanged. The direct-boot test kernel exposed no DMI.
The representation on this host was 70 bytes. Never depend on its size
or derive it from the DMI strings. An exact move needs to carry the
validated opaque value under the source fence and durably install it before
the receiving VM boots. Do not run both copies at once.

## Debian cloud image on EFI

On Apple Silicon running macOS 27.0.1, revision `97b4e199a` passed both
[Mac image tests](../../crates/tests/e2e/tests/macos/image_worker.rs)
with the experimental package then called `roost-node-wasmi-images`.
The [current package](image-worker.md) includes the worker. The owner pulled the
pinned Debian 13 ARM64 QCOW2 over HTTPS for VZ and imported a local copy for
QEMU/HVF. The latter used a signed QEMU and matching ARM64 EFI firmware.
The stock node at that revision refused the pull before contacting the origin, rejected the
local import and allowed a blank volume.

Each `arm64-linux-v1` guest booted a 3 GiB raw disk matching the expected
SHA-256. Debian used NoCloud and had only the loopback interface. The
second EFI boot reported a different boot ID, the same root filesystem
UUID and disk serial, and the file saved during the first boot.

In a separate VZ walkthrough on the same build, the owner ran `roostd user up`
with automatic runtime discovery. The guest wrote its first boot ID to disk
and printed it alongside the current ID after each boot. The log markers took
125.5 s and 122.4 s to appear. `roost vm log web --previous` returned the
first marker. Both normal stops completed within five seconds. Protection
removal, VM deletion, image deletion preview and cleanup all passed.

An earlier VZ test at `52e171677` supplied a locally built ARM64 agent on
a separate data disk and installed it through cloud-init. Offline SSH as
`debian` preserved the host key and a file across a cold restart. The
[walkthrough](../guide/mac-debian.md) uses the boot log and needs no agent.
See the [worker limits](image-worker.md) for format and budget restrictions.

## Interfaces and remaining gates

* VZ forwards and restricted networking need enforcement tests. Keep HVF
  networking and vsock disabled. Verify automatic guest agent installation
  and access from the standard Mac packages.
* The Linux branch owns the shared API, placement and conversion logic.
  A reset discards firmware state. The volume serial and Roost VM ID survive.
  No result here establishes live migration or cross-architecture execution.
* Keep exact VZ moves and restore-over blocked. The key helper must be
  available beside the running daemon and the disk helper beside the
  pinned proxy. Backup restore-as creates a new identity.
* The image worker confines the decoder using Wasmi and limits the
  native host process. Keep image intake gated on the worker probe. Public-only
  delegated pulls still require Darwin route discovery. Track
  [host isolation](../untrusted-guests.md) separately from boot tests.
* HVF offers independent raw volumes. Do not offer overlays without a
  checked backing image. Test login-session configuration separately.

All tests use isolated instance paths and disposable disks. Do not use
personal signing identities, host activation, remote builders or uploads.
