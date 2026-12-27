# Test NoCloud on an offline ARM64 Linux guest

This opt-in test boots a disposable Alpine 3.25.1 EFI guest twice through
the Apple Silicon user node on each selected backend. Berth supplies a
separate read-only `cidata` disk on each boot. The guest runs cloud-init
26.2.1 with only loopback networking.

## Prepare the host

Follow [Build a user node](macos-lab.md#build-a-user-node) from the repository
root. Keep `BERTH_BUNDLE` pointing to a private bundle with the VZ helper
and proxy. Check that its signed helper reports `efi` and `seed` as true
when invoked with `probe`. The runner uses `target/debug/{berth,berthd}`
unless you set `BERTH_BIN_DIR` to the directory containing those programs.
Use a logged-in session with Python 3.9 or newer. For QEMU/HVF, follow
[Test both EFI backends](macos-lab.md#test-both-efi-backends) to add `qemu`,
`ovmf-code` and `ovmf-vars` to a fresh bundle. Only the bundle is needed
from that step. Build the Alpine image below for this test.

Prepare the four inputs listed by `scripts/make-arm-fixture --help` in
one directory. If you have a local cache, set `inputs` to its path.
Otherwise these commands in Bash or Zsh fetch the published base files
on the host. The build checks all four SHA-256 hashes using
[the shared fixture](../../scripts/make-arm-fixture) before extracting them.

```sh
umask 077
inputs=$(mktemp -d "$PWD/target/cloud-inputs.XXXXXXXX")
base=https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/aarch64
for src in alpine-minirootfs-3.25.1-aarch64.tar.gz netboot-3.25.1/{vmlinuz-virt,modloop-virt}; do
  curl -q -fsS --max-time 120 "$base/$src" -o "$inputs/${src##*/}"
done
loader=/nix/store/vvzrm94z50vsapw300sjk23zc2f0dfnf-systemd-260.5/lib/systemd/boot/efi/systemd-bootaa64.efi
nix store cat --store https://cache.nixos.org "$loader" > "$inputs/systemd-bootaa64.efi"
```

## Build and boot

The build needs Bash, GNU coreutils, GNU tar, cpio, gzip, mtools,
squashfs-tools, gptfdisk and e2fsprogs with tar input support. With these
tools on PATH, run the following from the checkout. Supply a directory of
the 96 [pinned APKs](../../scripts/macos/fixtures/cloud-init/packages) as the last argument for an offline
build. The explicit `--fetch` variant below downloads them from Alpine's
v3.25 aarch64 repositories into temporary storage on the host.

```sh
umask 077
work=$(mktemp -d "$PWD/target/cloud-test.XXXXXXXX")
scripts/macos/fixtures/cloud-init/build "$work/cloud.raw" "$inputs" --fetch
scripts/macos/fixtures/cloud-init/run --backend vz "$work/cloud.raw"
scripts/macos/fixtures/cloud-init/run --backend qemu "$work/cloud.raw"
```

For the build alone, a local Nix shell with cached inputs also works.

```sh
nix shell --offline --option builders '' --option post-build-hook '' --no-write-lock-file \
  nixpkgs#{coreutils,gnutar,cpio,gzip,mtools,squashfsTools,gptfdisk,e2fsprogs} \
  -c scripts/macos/fixtures/cloud-init/build "$work/offline.raw" "$inputs" "$apks"
```

The build refuses to overwrite an image. It checks each APK against its
pinned whole-file SHA-256 digest. The pins came from Alpine's signed main
and community indexes, verified with the pinned minirootfs key
`alpine-devel@lists.alpinelinux.org-616ae350.rsa.pub`. Each package's
control archive matched its index entry and the payload matched the
`datahash` in that archive. If an older package disappears from the mirror,
use a matching cached copy. The guest installs the packages with
`apk add --no-network` and the distribution's signature checks enabled.

## Read the result

Use only the freshly built test image. Each invocation creates a private
instance under `/tmp`, provisions one stopped VM with no NIC, then copies
the 256 MiB fixture into its blank 1 GiB disk under the VM lock. It checks
the serial console on both boots and removes its jobs and instance on exit.
The input image stays available for another run. Omitting `--backend`
selects VZ.

Expect two lines per backend with different incarnation IDs, the same
VM ID and hostname, and `NoCloud done`. The first line reports `prior fresh`. The
second reports the random file contents from the first boot before
cloud-init runs again. Both boots must see `berth-seed` read-only,
`DataSourceNoCloud [seed=/dev/vdb]`, the VM ID as the NoCloud instance ID,
the requested hostname and the file written by `userData`, with no
cloud-init errors.

The fixture's [test init](../../scripts/macos/fixtures/cloud-init/guest-init) invokes the four
cloud-init stages with a small offline module list. It restores the
saved hostname at boot and powers off after reporting the result.
Stock OpenRC startup, SSH, networking and agent installation are outside
this test.
