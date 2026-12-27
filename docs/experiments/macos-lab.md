# Apple Silicon guest lab

For a first VM, use the [Mac user guide](../macos.md). This lab builds
disposable guests for testing changes to the runtime. The
[hardware log](macos-rc2.md) records results for particular revisions.

* [Direct VZ boot and serial console](#probe-the-vz-helper)
* [Build a user node](#build-a-user-node) and [exercise a fleet](#run-the-end-to-end-tests)
* [Test both EFI backends](#test-both-efi-backends), [install a persistent guest](#install-a-persistent-alpine-guest) and [exercise the agent](#test-agent-tcp-access)
* [NoCloud](macos-cloud-init.md), [isolated networking](macos-network.md) and [nested KVM](macos-nested.md)
* [Check the private packages on ferrum](#check-the-private-packages-on-ferrum) or [run a node by hand](#try-a-disposable-instance-by-hand)

## Probe the VZ helper

Run from the repository root on Apple Silicon with Command Line Tools,
Python 3.9+ and a terminal allowed to use Virtualization.framework. The Swift
helper is the only executable that needs the virtualization entitlement.
The build signs it ad hoc, using no personal identity.

```sh
sysctl kern.hv_support
xcrun --show-sdk-version
scripts/build-vz
codesign -d --entitlements - target/debug/berth-vz
target/debug/berth-vz probe
```

The sysctl should be 1. The probe checks its entitlement and VZ availability
and prints the framework's memory and CPU limits. A sandbox can hide
virtualization support even on suitable hardware.

Use trusted, local guest inputs. The following immutable store paths were
available on ferrum. Other builds need an uncompressed ARM64 Linux Image
with initramfs, devtmpfs, virtio PCI, console, block, network, GPIO keys and
evdev built in, plus a static ARM64 BusyBox with networking applets.

```sh
kernel=/nix/store/7fpxjsg1qa5sw9xcghvyh3wwklv48yy1-linux-6.12.49/Image
busybox=/nix/store/28nzi2v91ncawdkjvi3n5cxkr5h56y20-busybox-static-aarch64-unknown-linux-musl-1.37.0/bin/busybox
bootloader=/nix/store/psk3q50fzri1v50qigq5ffbmkcw67d1h-systemd-257.8/lib/systemd/boot/efi/systemd-bootaa64.efi
scripts/macos/probes/test-vz "$kernel" "$busybox"
scripts/macos/probes/test-vz "$kernel" "$busybox" --network
scripts/macos/probes/test-vz "$kernel" "$busybox" --efi "$bootloader"
```

Each test creates a temporary 16 MiB raw disk, boots Linux, writes and
syncs a random value via the serial console, requests shutdown through
the virtual power button and starts the VM again. It checks the guest
disk serial and contents, the saved VZ machine identifier and forced stop.
It also checks that a damaged identifier and the wrong kernel format fail.

The first test has no NIC. The second adds one VZ NAT device and checks
the guest MAC on both boots, DHCP and a TCP response from the guest to
the host. The fixture configures only the directly connected subnet,
without DNS or a default route. VZ NAT permits host access, so use it
only with trusted guests and explicit `reach: all`.

The third boots a disposable read-only EFI disk via systemd-boot. It saves
the same value in an EFI variable and on a second disk and checks both after
power-off. The initramfs is the root filesystem in all three tests.

For the node test, `scripts/macos/fixtures/initrd "$busybox" target/guest.cpio` creates
the same throwaway initramfs at a new path. It provides a **root shell**
on hvc0 and handles the virtual power button. Use only disposable disks.
The helper's `run` subcommand reserves stdin and stdout for hvc0 and
reports readiness on stderr. SIGUSR1 requests a guest shutdown. SIGTERM
forces a stop and can lose unsynced writes.

## Build a user node

Use the checkout's Nix development shell for Rust and the local Command
Line Tools for Swift. Keep the socket directory short on Darwin. From the
same shell as the boot test, export the input paths before entering the
development shell. Run the remaining commands there so that `just`,
`cargo-nextest` and `flock` are available.

```sh
unset ROOST_GUEST_AGENT BERTH_GUEST_AGENT
export kernel busybox bootloader
nix develop --option builders '' --option post-build-hook '' --no-write-lock-file
export TMPDIR=/private/tmp CARGO_BUILD_JOBS=6 CARGO_INCREMENTAL=0
cargo build --locked -p berthd -p berth -p berth-vmm-proxy -p berth-archive
just test berth-backend-vz
just test berth-node --lib
just test-macos-helpers
umask 077
runtime=$(mktemp -d "$PWD/target/vz.XXXXXXXX")
export BERTH_BIN_DIR="$runtime" BERTH_FIXTURES="$runtime/fixtures"
mkdir "$BERTH_FIXTURES"
cp target/debug/{berth,berthd,berth-vz,berth-vmm-proxy,berth-archive} "$BERTH_BIN_DIR/"
ln -s berth "$BERTH_BIN_DIR/roost"
ln -s berthd "$BERTH_BIN_DIR/roostd"
cp -L "$busybox" "$BERTH_FIXTURES/busybox"
scripts/macos/fixtures/initrd "$busybox" "$runtime/initrd"
export BERTH_BUNDLE="$runtime/bundle.toml"
cat > "$BERTH_BUNDLE" <<EOF
vz = "$runtime/berth-vz"
vmm-proxy = "$runtime/berth-vmm-proxy"
kernel = "$kernel"
initrd = "$runtime/initrd"
EOF
```

Berth pins the bundle text. Keep every referenced file at its absolute path
and unchanged while any VM uses it. Replacing the bytes at the same path
does not change the runtime ID. Use a fresh directory for each build.

## Run the end-to-end tests

Run the [Rust guest tests](../../crates/tests/e2e/tests/macos/) from
the checkout in a logged-in Apple Silicon session. Each test creates
private state, sockets, keys and launchd jobs. The direct node test
writes to the beginning of its disposable disk. The VZ node tests use
NAT with host access. Use only trusted guest inputs.

Keep all three environment variables set to trusted absolute paths.
`BERTH_BIN_DIR` selects the binaries, `BERTH_BUNDLE` selects the runtime
file and `BERTH_FIXTURES` holds the guest inputs. Use a private directory
on APFS and regular files owned by your login with one hard link each.
The archive worker must be beside both the daemon and the proxy.
Each test uses the binaries from those paths. Rebuild them and make
a fresh bundle after changing the runtime.

`just test-macos-helpers` checks the harness without starting a guest.
`just e2e macos` runs all the guest cases. Append a module or test
name for a subset. Start with these cases using only the direct boot
bundle.

```sh
just e2e macos node::vz_direct
just e2e macos node::crossed_instances
just e2e macos fleet::
just e2e macos pause::vz_direct
```

For the full suite, prepare the inputs in the next sections, including
the older proxy, the guest that ignores shutdown and the agent.
Then build the [NoCloud image](macos-cloud-init.md) and [nested fixtures](macos-nested.md#run-through-berth-and-launchd).
Run `just e2e macos` with `BERTH_BUNDLE="$BERTH_FIXTURES/nested.toml"`.
The default suite expects nested virtualization on both backends.

The direct node test verifies an interactive serial command, a random TCP
response over VZ NAT and a synced disk write. It kills its temporary
daemon and checks that launchd restarts it with the same VM still running. It checks the
VZ machine identifier, guest-visible disk serial, MAC, ABI and saved data
across power-button shutdown, start, restart and a node down/up cycle. Separate cases check crossed instance paths. The suite also checks
unsupported requests, forced stop, deletion and job cleanup.

The fleet test binds two nodes to loopback and joins the VZ node by invitation.
A signed client reaches it through a home node using the fake backend.
Placement sends direct Linux boot to VZ and an explicit EFI boot order to
the fake node.
Only the ARM guest boots. It has no NIC. The signed client reads its
console, pauses and resumes the same VM via the home node, then shuts
it down and checks that incompatible placements and moves are refused.

## Test both EFI backends

Use the same private runtime directory. Leave the direct boot bundle
intact. Sign both the VZ helper and the HVF-enabled QEMU. Use matching
firmware from the same QEMU build.
On ferrum the following ad hoc signed QEMU worked with the inputs above.

```sh
qemu=/nix/store/jv46s9fmbhxxrnhw02qa8gz7icljnand-qemu-11.1.2
codesign --verify --strict "$qemu/bin/qemu-system-aarch64"
codesign -d --entitlements - "$qemu/bin/qemu-system-aarch64"
scripts/macos/fixtures/efi-disk "$kernel" "$runtime/initrd" "$bootloader" "$BERTH_FIXTURES/guest.raw"
export BERTH_BUNDLE="$runtime/efi.toml"
cp "$runtime/bundle.toml" "$BERTH_BUNDLE"
cat >>"$BERTH_BUNDLE" <<EOF
qemu = "$qemu/bin/qemu-system-aarch64"
ovmf-code = "$qemu/share/qemu/edk2-aarch64-code.fd"
ovmf-vars = "$qemu/share/qemu/edk2-arm-vars.fd"
EOF
just e2e macos node::
just e2e macos pause::vz_efi
just e2e macos pause::hvf_efi
just e2e macos snapshot::
```

The 97 MiB EFI input uses an initramfs shell. Each test copies it to the
start of a new 1 GiB disk. The pause test writes beyond the EFI partition,
disconnects the daemon, reattaches the console while paused and confirms
the same Linux boot ID and RAM after resume. It also checks a guest reboot.
The snapshot test restores both disk and EFI data to the same VM.

For a compatibility check, copy the EFI bundle to
`$BERTH_FIXTURES/old.toml` and change only its `vmm-proxy` entry to
the absolute path of a trusted protocol 2.0 proxy. Keep `BERTH_BUNDLE`
pointing to the current EFI bundle. Run `just e2e macos pause::old_proxy_`
to check both commands are refused and the guest stays running on
direct VZ, EFI VZ and EFI HVF.

### Test a guest that ignores shutdown

The `stop::` cases require a separate 97 MiB EFI image named
`ignore.raw`. Its initramfs records the power button event and keeps
the guest running. The tests shorten a pending 14-second grace period
or force an immediate stop. They check the same operation ID, the
revised deadline and the final stop reason. Use the same kernel,
initramfs and bootloader as for the EFI tests above.

```sh
scripts/macos/fixtures/efi-disk --ignore-power "$kernel" "$runtime/initrd" "$bootloader" "$BERTH_FIXTURES/ignore.raw"
just e2e macos stop::
```

### Test encrypted backups

The encrypted backup test creates a private APFS vault and a temporary
recovery sheet. Darwin cannot establish physical disk independence, so
backup requires explicit `--same-disk`. Losing one drive could lose both
copies. It refuses a running guest, a missing helper and `--over`.
Restore with `--as` requires a complete backup from the current node in
the current fleet and a matching EFI backend. Use `--backend vz` or
`--backend qemu` when the other engine is first. The test verifies the
signed layout through `backup open` before starting a restored VM.
It allocates a new VM ID, serials, volumes and VZ identity where applicable.
Guest files and credentials can still identify the source. Test without
a network. See [backup evidence and restrictions](macos-rc2.md#encrypted-backup-and-restore-as).

The `backup::` module includes installer cases that require the static
ARM64 BusyBox and a pinned digest. A temporary direct VZ guest checks
that the entire target is blank and verifies the write. The test checks
backup refusal for the attached volume, clones to a VM-owned disk and
deletes the original before backing up the clone. This path needs both
backends.

Pin each freshly generated, trusted image once. Each `.sha256` file
must contain exactly 64 lowercase hex digits and at most one trailing
newline, without a filename. Keep the trusted digest across reruns.
For an externally supplied image, get the digest independently from
the trusted producer.

```sh
shasum -a 256 "$BERTH_FIXTURES/guest.raw" | cut -d' ' -f1 > "$BERTH_FIXTURES/guest.raw.sha256"
just e2e macos backup::
```

## Install a persistent Alpine guest

For a persistent ext4 root, follow `scripts/make-arm-fixture --help` with
`"$BERTH_FIXTURES/alpine.raw"` as the new output path. Disable remote
builders and post-build hooks for local Nix commands, including when
using cached inputs.
The following tests deliberately reset EFI during a backend change.
They run the same Alpine disk in both directions and check a fresh guest
write at every step. The move test uses two loopback nodes on this Mac.

```sh
shasum -a 256 "$BERTH_FIXTURES/alpine.raw" | cut -d' ' -f1 > "$BERTH_FIXTURES/alpine.raw.sha256"
just e2e macos install::
just e2e macos switch::
just e2e macos moving::
```

The installer cases check the pinned digest before using the guest.
The switch and move cases include interruption and recovery. They use
local launchd instances on one Mac. A physical cross-host move needs
a separate test.

## Test agent TCP access

For VZ TCP access through the guest agent without a NIC, use matching
`vmw_vsock` kernel modules and a static ARM64 Linux `berth-agent` binary.
The test embeds the agent into a separate initramfs, checks three TCP
sessions and verifies a port denied by guest policy. Set `agent` to its
absolute path before running these commands.

```sh
modules=/nix/store/4fcmdg54s0fip2vz06x9wnlmkydx13hn-linux-6.12.49-modules/lib/modules/6.12.49/kernel/net/vmw_vsock
cp -L "$kernel" "$BERTH_FIXTURES/kernel"
cp -L "$agent" "$BERTH_FIXTURES/agent"
cp -RL "$modules" "$BERTH_FIXTURES/modules"
just e2e macos connect::
```

## Check the private packages on ferrum

The [Nix setup guide](../nix-darwin.md) describes the two distribution builds
and the nix-darwin module. The private package directory is
`$HOME/berth-rc2/packages/<full-commit-id>`. Keep the Nix output links
at their original paths so the garbage collector retains their targets.
Each directory has `client`, `node`, `scan` and `module-check` links.
The scan records the exact two store paths and version it inspected.
The module check evaluates fixture settings without activating them.

After setting `sha` to the reconciled full commit ID, run these checks
from the matching checkout in Bash with `jq` on PATH.

```sh
set -eu
test "$(git rev-parse HEAD)" = "$sha"
packages="$HOME/berth-rc2/packages/$sha"
read -r client node version < "$packages/scan"
test "$(readlink "$packages/client")" = "$client"
test "$(readlink "$packages/node")" = "$node"
test "$version" = 0.1.0-rc.2
test -e "$packages/module-check"
scripts/check-macos-dist "$client" "$node" "$version"
"$node/bin/roost-vz" probe | jq -e '.efi and .seed and .pause and .vsock and .nested'
```

The host check verifies the packaged code signatures, program versions
and the signed VZ probe. Nesting is expected on ferrum. Keep the guest
inputs and the signed QEMU and firmware paths available separately.
For packaged tests, use a fresh bundle with `vz` and `vmm-proxy` under
`$node/bin`. The test harness looks for the compatibility names. In a
fresh private directory, link `berth` from `$client/bin` and `berthd`,
`berth-vmm-proxy`, `berth-archive` and `berth-vz` from `$node/bin`.
Set `BERTH_BIN_DIR` to that directory's absolute path. The package
checks do not boot guests or activate a service.

## Try a disposable instance by hand

Keep the direct Linux bundle from [the node build](#build-a-user-node).
The [manual launch](../macos.md#start-a-user-node) uses the same initramfs,
checks the console, pauses and resumes, and walks through shutdown.
Use the debug PATH instructions there for this build.
