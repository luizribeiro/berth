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
same shell as the boot test, with `kernel` and `busybox` still set, run

```sh
nix develop --option builders '' --option post-build-hook '' --no-write-lock-file -c bash -ec '
  export TMPDIR=/private/tmp CARGO_BUILD_JOBS=6 CARGO_INCREMENTAL=0
  cargo build --locked -p berthd -p berth -p berth-vmm-proxy -p berth-archive
  just test berth-backend-vz
  just test berth-node --lib
'
umask 077
runtime=$(mktemp -d "$PWD/target/vz.XXXXXXXX")
cp target/debug/berth-vz target/debug/berth-vmm-proxy target/debug/berth-archive "$runtime/"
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

Run both from the repository root in a user login session with the bundle
above. They create their own private state, sockets, keys and jobs. The node
test writes directly to the beginning of its blank disk.

```sh
unset BERTH_BIN_DIR
scripts/macos/test-node
scripts/macos/test-fleet
```

The node test verifies an interactive serial command, a random TCP response
over VZ NAT and a synced disk write. It kills its own temporary daemon and
checks that launchd restarts it with the same VM still running. It checks the
VZ machine identifier, guest-visible disk serial, MAC, ABI and saved data
across power-button shutdown, start, restart and a node down/up cycle. It
also tests incorrect instance paths, unsupported requests, forced stop,
deletion and job cleanup.

The fleet test binds two nodes to loopback and joins the VZ node by invitation.
A signed client reaches it through a home node using the fake backend.
Placement sends direct Linux boot to VZ and an explicit EFI boot order to
the fake node.
Only the ARM guest boots. It has no NIC. The signed client reads its
console, pauses and resumes the same VM via the home node, then shuts
it down and checks that incompatible placements and moves are refused.

## Test both EFI backends

Use the fresh runtime directory created above. Leave the direct boot bundle intact. The tests assume that `berth-archive`
is beside both the daemon and the proxy. The VZ helper and the HVF-enabled
QEMU must be signed. Use matching firmware from the same QEMU build.
On ferrum the following ad hoc signed QEMU worked with the inputs above.

```sh
qemu=/nix/store/jv46s9fmbhxxrnhw02qa8gz7icljnand-qemu-11.1.2
codesign --verify --strict "$qemu/bin/qemu-system-aarch64"
codesign -d --entitlements - "$qemu/bin/qemu-system-aarch64"
scripts/macos/fixtures/efi-disk "$kernel" "$runtime/initrd" "$bootloader" "$runtime/guest.raw"
export BERTH_BUNDLE="$runtime/efi.toml"
cp "$runtime/bundle.toml" "$BERTH_BUNDLE"
cat >>"$BERTH_BUNDLE" <<EOF
qemu = "$qemu/bin/qemu-system-aarch64"
ovmf-code = "$qemu/share/qemu/edk2-aarch64-code.fd"
ovmf-vars = "$qemu/share/qemu/edk2-arm-vars.fd"
EOF
scripts/macos/test-pause --backend vz
for engine in vz qemu; do
  scripts/macos/test-pause --backend "$engine" --efi-disk "$runtime/guest.raw"
  scripts/macos/test-snapshot --backend "$engine" "$runtime/guest.raw"
  scripts/macos/test-backup --backend "$engine" "$runtime/guest.raw"
done
scripts/macos/test-backup --missing-worker "$runtime/guest.raw"
```

The 97 MiB EFI input uses an initramfs shell. Each test copies it to the
start of a new 1 GiB disk. The pause test writes beyond the EFI partition,
disconnects the daemon, reattaches the console while paused and confirms
the same Linux boot ID and RAM after resume. It also checks a guest reboot.
The snapshot test restores both disk and EFI data to the same VM.
For a compatibility check, point a separate bundle at a 2.0 proxy and
append `--expect-old-proxy` to the pause test. The current client and
daemon should refuse both commands and leave the guest running.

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

To install the same trusted EFI fixture using Berth volume commands,
supply its digest and static ARM64 BusyBox. A temporary direct VZ guest
checks that the entire target is blank and verifies the write. The test
confirms backup refusal for the attached volume, clones to a VM-owned
disk and deletes the original before backing up the clone. Use only the
fresh fixtures generated in this guide. This path needs both backends.

```sh
digest=$(shasum -a 256 "$runtime/guest.raw" | cut -d' ' -f1)
for engine in vz qemu; do
  scripts/macos/test-backup --backend "$engine" --install-with "$busybox" \
    --sha256 "$digest" "$runtime/guest.raw"
done
```

## Install a persistent Alpine guest

For a persistent ext4 root, follow `scripts/make-arm-fixture --help` with
a new output path such as `"$runtime/alpine.raw"`. Use local Nix commands with
remote builders and post-build hooks disabled, including for cached inputs.
The following tests deliberately reset EFI during a backend change.
They run the same Alpine disk in both directions and check a fresh guest
write at every step. The move test uses two loopback nodes on this Mac.

```sh
digest=$(shasum -a 256 "$runtime/alpine.raw" | cut -d' ' -f1)
for first in vz qemu; do
  scripts/macos/test-install "$runtime/alpine.raw" --first "$first" \
    --busybox "$busybox" --sha256 "$digest"
  scripts/macos/test-switch "$runtime/alpine.raw" --first "$first" --interrupt
  scripts/macos/test-move "$runtime/alpine.raw" --first "$first" --interrupt
done
```

## Test agent TCP access

For VZ TCP access through the guest agent without a NIC, use matching
`vmw_vsock` kernel modules and a static ARM64 Linux `berth-agent` binary.
The test embeds the agent into a separate initramfs, checks three TCP
sessions and verifies a port denied by guest policy. Set `agent` to its
absolute path before running this command.

```sh
modules=/nix/store/4fcmdg54s0fip2vz06x9wnlmkydx13hn-linux-6.12.49-modules/lib/modules/6.12.49/kernel/net/vmw_vsock
scripts/macos/test-connect "$kernel" "$busybox" "$modules" "$agent" --helper "$runtime/berth-vz"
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
"$node/bin/berth-vz" probe | jq -e '.efi and .seed and .pause and .vsock and .nested'
```

The host check verifies all five code signatures, both program versions
and the signed VZ probe. Nesting is expected on ferrum. Keep the guest
inputs and the signed QEMU and firmware paths available separately.
For packaged tests, use a fresh bundle with `vz` and `vmm-proxy` under
`$node/bin`. Put links to the client and node binaries together in a
fresh private directory and set `BERTH_BIN_DIR` to it. The package
checks do not boot guests or activate a service.

## Try a disposable instance by hand

Keep the direct Linux bundle from [the node build](#build-a-user-node).
The [manual launch](../macos.md#start-a-user-node) uses the same initramfs,
checks the console, pauses and resumes, and walks through shutdown.
Use the debug PATH instructions there for this build.
