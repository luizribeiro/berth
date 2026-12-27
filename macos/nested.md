# ARM64 Linux KVM inside a VZ guest

Nesting is opt-in. The host helper enables it only for `run --nested`.
The portable profile keeps it off. The helper's `probe` reports `nested`
as a Boolean. Treat an omitted field as unsupported.

The Command Line Tools build enables the nested API when the selected
macOS SDK is 15 or newer. At runtime the helper also checks for macOS 15
or later and asks Virtualization.framework whether the hardware and
host policy permit nesting. A build without `BERTH_VZ_NESTED`, including
one built against SDK 13.3, reports false. An explicit unsupported request
fails before creation of the machine identity.

## Run the isolated test

Use Python 3.9 or later, Zig with the ARM64 Linux headers, an uncompressed
ARM64 Linux Image with KVM built in, and a static ARM64 BusyBox. From the
private checkout on ferrum these local files worked.

```sh
kernel=/nix/store/7fpxjsg1qa5sw9xcghvyh3wwklv48yy1-linux-6.12.49/Image
busybox=/nix/store/28nzi2v91ncawdkjvi3n5cxkr5h56y20-busybox-static-aarch64-unknown-linux-musl-1.37.0/bin/busybox
zig=/nix/store/3q4mq52v6s59n82npsdhn9icm99arkc3-zig-0.16.0/bin/zig
macos/build
target/debug/berth-vz probe
macos/test-vz-nested "$kernel" "$busybox" --zig "$zig"
```

The test gives Linux two vCPUs, 512 MiB of memory, a disposable initramfs
and a serial console. It attaches no network or persistent disk. All three
boots use the same VZ machine identity. They stop via the virtual power button.

1. The first boot uses the default and checks that `/dev/kvm` is absent.
2. With `--nested`, the guest opens `/dev/kvm`, creates a VM with one
   vCPU and a page of RAM, and calls `KVM_RUN`. The inner ARM64 program
   increments 41 and writes the answer to an unmapped address. The test
   checks the exit type, write direction, address, width and value. Success
   prints `KVM-PASS arm64 MMIO 42`.
3. The last boot omits `--nested` and checks that KVM is absent again.

On ferrum, Linux 6.12.49 reported EL1 on the default boot and EL2 with
KVM nVHE initialized on the opted-in boot. The inner CPU executed both
instructions. This checks basic CPU execution and a memory-mapped I/O exit.
It does not exercise a complete second Linux boot or live migration.

For a helper built without the nested API, add
`--helper /absolute/path/to/berth-vz --expect-unsupported`. This checks
rejection of `--nested` both before the first boot and after creating the
default guest, and verifies that the identity stays unchanged.

To reuse the guest with a separate disposable node, add
`--write-initrd /absolute/new/path/inner.cpio` to save the tested initramfs.
Select the same kernel and that file in the private runtime bundle. Run
`/kvm-proof` on the guest console to repeat the inner CPU test.
