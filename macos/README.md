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
macos/test-vz "$kernel" "$busybox"
macos/test-vz "$kernel" "$busybox" --network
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

For the node test, `macos/initrd "$busybox" target/guest.cpio` creates
the same throwaway initramfs at a new path. It provides a **root shell**
on hvc0 and handles the virtual power button. Use only disposable disks.
The helper's `run` subcommand reserves stdin and stdout for hvc0 and
reports readiness on stderr. SIGUSR1 requests a guest shutdown. SIGTERM
forces a stop and can lose unsynced writes.
