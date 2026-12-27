# Nested ARM64 Linux on Apple Silicon

Nesting is off by default. Request it when creating a VM with
`roost vm create NAME --nested` or `cpu.nested = true`. The choice is
part of the guest ABI. An explicit request needs a node offering
`cpu.nested`. The `arm64-linux-v1` portable profile requires nesting off.

* **VZ** supports direct Linux boot and EFI. The Command Line Tools build
  enables the nested API with macOS SDK 15 or newer. The Nix build also
  requires Swift 6 or newer and checks the SDK selected by its build hooks.
  Both helpers target macOS 13. At runtime, nesting requires macOS 15 or
  later and a positive `VZGenericPlatformConfiguration.isNestedVirtualizationSupported`.
  A helper built without `ROOST_VZ_NESTED` reports `nested: false`.
  An omitted field also means unsupported. The helper rejects an unavailable
  `run --nested` before creating a machine identity.
* **QEMU/HVF** uses EFI. Roost probes the selected QEMU with HVF and
  `virtualization=on,gic-version=3` separately from the ordinary boot
  configuration. The node offers nesting only if this EL2 probe succeeds.
  Firmware and guest support still matter.

## Build the disposable guest

Run from this checkout in a user login session. Use the local
[Darwin node build](macos-lab.md#build-a-user-node) for `roost`, `roostd`
and `roost-vmm-proxy`. Keep `ROOST_BIN_DIR` and `ROOST_FIXTURES` set to
the trusted absolute paths from that guide. Run these commands in the
same development shell. They need Python 3.9+, Zig, an uncompressed ARM64 kernel with KVM built
in, and static ARM64 BusyBox with `taskset`. These inputs worked on ferrum.
The initramfs gives a root shell on the serial console. Keep it private
and use it only with disposable disks.

```sh
umask 077
work=$(mktemp -d "$PWD/target/nested.XXXXXXXX")
kernel=/nix/store/7fpxjsg1qa5sw9xcghvyh3wwklv48yy1-linux-6.12.49/Image
busybox=/nix/store/28nzi2v91ncawdkjvi3n5cxkr5h56y20-busybox-static-aarch64-unknown-linux-musl-1.37.0/bin/busybox
zig=/nix/store/3q4mq52v6s59n82npsdhn9icm99arkc3-zig-0.16.0/bin/zig
scripts/build-vz "$work/roost-vz"
"$work/roost-vz" probe
scripts/macos/probes/test-vz-nested "$kernel" "$busybox" --zig "$zig" \
  --helper "$work/roost-vz" --write-initrd "$work/inner.cpio"
```

This first test boots Linux without a disk or NIC three times under
one VZ machine identity. It checks that KVM is absent by default, works
with nesting enabled and is absent again on the next ordinary boot.
For an older helper that reports no nesting, use `--expect-unsupported`
on this command. It checks for explicit refusal before and after the
first default boot and verifies that the existing identity stays intact.

## Run through Roost and launchd

Use the same shell. The first four bundle entries suffice for direct VZ.
The tests create separate user instances in temporary directories. They
start and remove their own launchd jobs and attach no NIC. The generated
bundle and fixtures stay under `$work` so the next steps can reuse them.

```sh
export ROOST_BUNDLE="$work/direct.toml"
cat >"$ROOST_BUNDLE" <<EOF
vz = "$work/roost-vz"
vmm-proxy = "$ROOST_BIN_DIR/roost-vmm-proxy"
kernel = "$kernel"
initrd = "$work/inner.cpio"
EOF
just e2e macos nested::vz_direct
```

On ferrum, enabling EL2 with QEMU 11.1.2 could stall in the boot menus
before Linux wrote to the console. For this fixture we skip both menus.
`scripts/macos/fixtures/nested/efi-fixture` sets the EDK2 `Timeout` variable to zero in a
fresh copy and adds `timeout menu-disabled` to systemd-boot. The script
checks the digest of the blank 64 MiB variable template before writing
anything. Use the generated `guest.raw` and `vars.fd` together for HVF.
VZ creates its own variable store and can boot the same disk.

```sh
qemu=/nix/store/jv46s9fmbhxxrnhw02qa8gz7icljnand-qemu-11.1.2
bootloader=/nix/store/psk3q50fzri1v50qigq5ffbmkcw67d1h-systemd-257.8/lib/systemd/boot/efi/systemd-bootaa64.efi
mtools=/nix/store/yfyz10xh46i9ksrv1nkn7m8w7lsrh0y2-mtools-4.0.49/bin
codesign --verify --strict "$qemu/bin/qemu-system-aarch64"
codesign -d --entitlements - "$qemu/bin/qemu-system-aarch64"
PATH="$mtools:$PATH" scripts/macos/fixtures/nested/efi-fixture "$kernel" "$work/inner.cpio" \
  "$bootloader" "$qemu/share/qemu/edk2-arm-vars.fd" "$work/efi"
cp "$work/efi/guest.raw" "$ROOST_FIXTURES/nested.raw"
export ROOST_BUNDLE="$ROOST_FIXTURES/nested.toml"
cp "$work/direct.toml" "$ROOST_BUNDLE"
cat >>"$ROOST_BUNDLE" <<EOF
qemu = "$qemu/bin/qemu-system-aarch64"
ovmf-code = "$qemu/share/qemu/edk2-aarch64-code.fd"
ovmf-vars = "$work/efi/vars.fd"
EOF
just e2e macos nested::vz_efi
just e2e macos nested::qemu_efi
```

Use an ad hoc signed QEMU with `com.apple.security.hypervisor`. If a
backend cannot expose EL2, set `ROOST_EXPECT_UNSUPPORTED_NESTING=1`
for that backend's test. For example, on a host without HVF nesting, run
`ROOST_EXPECT_UNSUPPORTED_NESTING=1 just e2e macos nested::qemu_efi`.
That case requires rejection before VM creation and still boots default
and explicitly disabled guests. The standalone VZ probe keeps its
`--expect-unsupported` argument.

For the [full lab](macos-lab.md#run-the-end-to-end-tests), keep
`ROOST_BUNDLE` pointing to the newly created `nested.toml`. Its
initramfs adds `/kvm-proof` to the regular direct-boot fixture.
Keep the generated files in `$work` in place.

## What passed on ferrum

The [recorded hardware runs](macos-rc2.md#nested-arm64) used Linux 6.12.49
and passed on direct VZ, VZ EFI and QEMU/HVF EFI. Each
node test checked the advertised capability and the portable profile
refusal. All guests had 512 MiB and two online CPUs. The default and
explicitly disabled boots returned `KVM-OFF`. The enabled guest booted
twice, keeping its VM ID, disk serial and ABI across stop/start. VZ
also kept its machine identifier.

On each enabled boot, the test pins `/kvm-proof` to each outer vCPU
in turn, pauses and resumes the outer VM through the public Roost CLI,
then repeats both checks. The Linux boot ID, RAM marker, runner, guest ABI
and disks stay the same. Each check starts a fresh inner vCPU. This leaves
continuity of a running inner VM across pause untested.

The program opens `/dev/kvm`, creates a one-vCPU VM with a page of RAM,
and runs two ARM64 instructions. The inner CPU adds one to 41 and stores
the result at an unmapped address. The test checks the MMIO exit type,
direction, address, width and value before printing
`KVM-PASS arm64 MMIO 42`. This demonstrates inner CPU execution.
It does not boot a second Linux kernel or establish the outer accelerator
by itself. The node's backend and accelerator checks supply that evidence.

## Experimental local RAM restore

Cold boot and stop/start work with nesting. **Restoring a nested HVF
guest from saved RAM remains blocked.** In the separate local QEMU test,
the restored outer guest retained its Linux boot ID and RAM contents,
but a new inner vCPU returned KVM exit 17 (`KVM_EXIT_INTERNAL_ERROR`).
The diagnostic exits 2 for this failure. To reproduce on disposable
copies of the generated inputs, run

```sh
scripts/macos/probes/test-hvf-save --nested --qemu "$qemu/bin/qemu-system-aarch64" \
  --code "$qemu/share/qemu/edk2-aarch64-code.fd" \
  --variables "$work/efi/vars.fd" --disk "$work/efi/guest.raw"
```

This separate experiment uses local QEMU state files. Roost does not
offer nested RAM restore. Live migration remains experimental.
