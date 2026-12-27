# ARM64 Linux boot test on Apple Silicon

Run from the repository root on macOS 13 or later with Command Line Tools,
Python 3.9+ and a terminal allowed to use Virtualization.framework. The Swift
helper is the only executable that needs the virtualization entitlement.
The build signs it ad hoc, using no personal identity.

```sh
sysctl kern.hv_support
xcrun --show-sdk-version
macos/build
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
macos/test-vz "$kernel" "$busybox"
macos/test-vz "$kernel" "$busybox" --network
macos/test-vz "$kernel" "$busybox" --efi "$bootloader"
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

For the node test, `macos/initrd "$busybox" target/guest.cpio` creates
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
macos/initrd "$busybox" "$runtime/initrd"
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
scripts/test-macos-node
scripts/test-macos-fleet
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

Use a fresh directory for this bundle. The tests assume that `berth-archive`
is beside both the daemon and the proxy. The VZ helper and the HVF-enabled
QEMU must be signed. Use matching firmware from the same QEMU build.
On ferrum the following ad hoc signed QEMU worked with the inputs above.

```sh
qemu=/nix/store/jv46s9fmbhxxrnhw02qa8gz7icljnand-qemu-11.1.2
codesign --verify --strict "$qemu/bin/qemu-system-aarch64"
codesign -d --entitlements - "$qemu/bin/qemu-system-aarch64"
macos/efi-disk "$kernel" "$runtime/initrd" "$bootloader" "$runtime/guest.raw"
export BERTH_BUNDLE="$runtime/efi.toml"
cp "$runtime/bundle.toml" "$BERTH_BUNDLE"
cat >>"$BERTH_BUNDLE" <<EOF
qemu = "$qemu/bin/qemu-system-aarch64"
ovmf-code = "$qemu/share/qemu/edk2-aarch64-code.fd"
ovmf-vars = "$qemu/share/qemu/edk2-arm-vars.fd"
EOF
scripts/test-macos-pause --backend vz
for engine in vz qemu; do
  scripts/test-macos-pause --backend "$engine" --efi-disk "$runtime/guest.raw"
  scripts/test-macos-snapshot --backend "$engine" "$runtime/guest.raw"
  scripts/test-macos-backup --backend "$engine" "$runtime/guest.raw"
done
scripts/test-macos-backup --missing-worker "$runtime/guest.raw"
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
a network. See [backup evidence and restrictions](RC2.md#encrypted-backup-and-restore-as).

To install the same trusted EFI fixture using Berth volume commands,
supply its digest and static ARM64 BusyBox. A temporary direct VZ guest
checks that the entire target is blank and verifies the write. The test
confirms backup refusal for the attached volume, clones to a VM-owned
disk and deletes the original before backing up the clone. Use only the
fresh fixtures generated in this guide. This path needs both backends.

```sh
digest=$(shasum -a 256 "$runtime/guest.raw" | cut -d' ' -f1)
for engine in vz qemu; do
  scripts/test-macos-backup --backend "$engine" --install-with "$busybox" \
    --sha256 "$digest" "$runtime/guest.raw"
done
```

For a persistent ext4 root, follow `scripts/make-arm-fixture --help` with
a new output path such as `"$runtime/alpine.raw"`. Use local Nix commands with
remote builders and post-build hooks disabled, including for cached inputs.
The following tests deliberately reset EFI during a backend change.
They run the same Alpine disk in both directions and check a fresh guest
write at every step. The move test uses two loopback nodes on this Mac.

```sh
digest=$(shasum -a 256 "$runtime/alpine.raw" | cut -d' ' -f1)
for first in vz qemu; do
  scripts/test-macos-install "$runtime/alpine.raw" --first "$first" \
    --busybox "$busybox" --sha256 "$digest"
  scripts/test-macos-switch "$runtime/alpine.raw" --first "$first" --interrupt
  scripts/test-macos-move "$runtime/alpine.raw" --first "$first" --interrupt
done
```

For VZ TCP access through the guest agent without a NIC, use matching
`vmw_vsock` kernel modules and a static ARM64 Linux `berth-agent` binary.
The test embeds the agent into a separate initramfs, checks three TCP
sessions and verifies a port denied by guest policy. Set `agent` to its
absolute path before running this command.

```sh
modules=/nix/store/4fcmdg54s0fip2vz06x9wnlmkydx13hn-linux-6.12.49-modules/lib/modules/6.12.49/kernel/net/vmw_vsock
scripts/test-macos-connect "$kernel" "$busybox" "$modules" "$agent" --helper "$runtime/berth-vz"
```

## Check the private packages on ferrum

The [Nix setup guide](nix.md) describes the two distribution builds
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

Keep the same environment for the daemon and client. The fixture has a
temporary root filesystem and a persistent blank data disk at /dev/vda.
It disables console echo. Leave the console with Ctrl-] followed by a dot.

```sh
unset BERTH_CONTEXT BERTH_RELAY_ONLY
export PATH="$PWD/target/debug:$PATH"
base=$(mktemp -d /tmp/br.XXXXXXXX)
export BERTH_INSTANCE=lab XDG_STATE_HOME="$base/state"
export XDG_RUNTIME_DIR="$base/run" XDG_CONFIG_HOME="$base/config"
berthd user up
berthd user status
berth vm create arm --protected off -f - <<'JSON'
{
  "arch": "aarch64",
  "firmware": {"kind": "linux"},
  "memory": {"mib": 512},
  "disks": {"root": {"source": "blank", "size": 1}},
  "agent": {"install": "off"},
  "runStrategy": "manual",
  "nics": {}
}
JSON
berth vm start arm
berth vm console arm
berth vm pause arm
berth vm show arm
berth vm resume arm
berth vm stop arm --grace 10s
berth vm start arm
berth vm restart arm --grace 10s
berth vm log arm
berth vm stop arm --grace 10s
berth vm delete arm
berthd user down
```

Use `"nics": {"lan": {"reach": "all"}}` for one NAT interface. The guest
prints its DHCP address on the console. VZ cannot enforce LAN or host
exclusions. Leave `nics` empty for a disconnected guest.

The daemon and each VM have separate jobs in the launchd user domain.
`berthd user down` leaves running VMs alone. Use `--stop-vms` to shut them
down too. For foreground diagnostics use `berthd --backend vz` with the
daemon down. Logs live under `$XDG_STATE_HOME/berth/$BERTH_INSTANCE` in
`node.log` and `vm/<id>/runner.log`. Keep the runtime directory stable and
use a private durable state directory for data you intend to keep. The test
directories and bundle under target are disposable. These jobs are scoped
to the user session. There is no system service or boot-time installation.

## Scope

Use trusted guests and one trusted local user. The VZ backend supports
direct ARM64 Linux boot with the node's kernel and initramfs, EFI boot with
a per-VM variable store, raw volumes and hvc0. Check `berth node capabilities`
for the enabled backends and their current limits. The
[Mac test log](RC2.md) records which configurations have run on hardware.
See the [NoCloud test](cloud-init.md) and [nested guest test](nested.md)
for the exact guest prerequisites.

Public pause and resume require a running proxy with protocol 2.1 or later.
Resume accepts a user pause. A guest suspend or disk error needs separate
handling. Pausing leaves guest memory in the running VMM.
See the [lifecycle checklist](../docs/vm-lifecycle.md) for the difference
between pausing a VM and saving execution state to disk.
Use restart for a fresh boot. Live migration remains experimental and is
unavailable on VZ. macOS guests are deferred.
