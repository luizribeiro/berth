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
Only the ARM guest boots. It has no NIC. The test reads its console, shuts
it down and checks that incompatible placements and moves are refused.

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

In-memory pause and resume have been exercised through the proxy.
See the [lifecycle checklist](../docs/vm-lifecycle.md) for the difference
between pausing a VM and saving execution state to disk.
Use restart for a fresh boot. Live migration remains experimental and is
unavailable on VZ. macOS guests are deferred.
