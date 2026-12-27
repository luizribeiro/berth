# Opt-in image worker

Linux defaults to the guarded native worker. The private Nix package
`roost-node-wasmi-images` selects Wasmi on Linux x86-64, Linux ARM64, and Apple
Silicon (Darwin 27 at runtime). Stock Mac nodes allow blank volumes and refuse
image inspection, import, pull, and conversion.

## Design and limits

Both workers use one Rust codec for RAW and QCOW2. Expansion requires clean,
standalone QCOW2 v3 with standard L2 entries and uncompressed or DEFLATE data.
Zstandard expansion is unavailable. The launcher clears the environment.
Linux workers close extra descriptors and apply a seccomp allowlist.

The bundled `wasm32-unknown-unknown` guest has no WASI. Its only imports are
`read_at` for bounded reads from a pinned read-only file and `emit` for bounded
RAW output. The broker checks pointers and limits bytes and calls. It verifies
the input digest before expansion and appends a 32-byte output digest after
successful, exact-length output. On Mac, Wasmi and its import table confine
the decoder. The Wasmi host process runs as the login user with resource and
file descriptor limits.

| Limit | Inspect | Expand |
| --- | ---: | ---: |
| Wall time / worker CPU | 30 s / 5 s | 30 min / 30 min |
| Wasmi fuel | 16 million | 256 billion |
| Worker stdout | At most 4 KiB | Expected RAW bytes plus 32-byte trailer |

The guest has up to 16 MiB of linear memory. Linux caps worker data at 64 MiB.
Darwin allows 128 MiB of virtual address space above the startup baseline.
The startup probe has 10 seconds and there are five worker slots. The wall
deadline covers host I/O. On cancellation, timeout, or overflow, the live
supervisor holds the slot through kill and reap. Storage publishes expanded RAW
only after a successful exit, exact length, digest verification, and EOF.
Budget exhaustion drops staged output. Storage permissions still apply.

## Storage measurements

On x86-64 Linux we compared the first sparse builds, interleaving three fresh
nodes per package with fake VM backends, real storage, restricted systemd
user units, and tmpfs. Each imported
the same 323.5 MiB Debian 13 ARM64 QCOW2 and converted it to 3 GiB RAW. All six
exports matched the expected SHA-256. Timings are local observations under load.

| Median | Native | Wasmi |
| --- | ---: | ---: |
| Import wall time | 1.138 s | 1.122 s |
| Conversion wall time | 8.716 s | 45.122 s |
| Conversion CPU, daemon and child | 12.068 s | 48.662 s |
| Peak service memory including tmpfs pages | 2.48 GiB | 2.49 GiB |

Sparse writes reduced additional space for each admitted RAW from 3 GiB to
1.08 GiB. In a separate native comparison, checking for zeroes in blocks
cut median conversion time from 8.666 s to 7.659 s and CPU time from 12.144 s
to 11.017 s. All six exports matched, with the same space use.

The Linux Wasmi helper is 2.53 MiB. A valid 4 GiB repeated-DEFLATE image
completed natively. Wasmi exhausted its fuel. The source stayed intact and the
destination name could be reused.

## Guest and supervisor checks

Linux x86-64 KVM covered native import and opt-in HTTPS pull. Both preserved
a file and SSH host key across a cold restart. ARM64 Linux 7.3.9 under QEMU TCG
passed 8 default supervisor tests and 11 with Wasmi enabled. Earlier TCG runs
covered Linux 5.10. Physical ARM64 Linux remains unverified.

On macOS 27.0.1 the local owner used `.#roost` and `.#roost-node-wasmi-images`
from the same checkout with a disposable home and instance. Roost discovered
VZ automatically. Use a clean shell with no saved fleet context.
Set `PUBLIC_KEY` to a `.pub` path and use `DEBIAN_URL` and
`QCOW_SHA` from the [Debian 13 ARM64 test](../../crates/tests/e2e/tests/macos/image_worker.rs).

```sh
roostd user up
roost --timeout 180s image pull debian-13 "$DEBIAN_URL" --sha256 "$QCOW_SHA" --arch aarch64
roost --timeout 180s vm create web --image debian-13 --profile arm64-linux-v1 --ssh-key "$PUBLIC_KEY"
roost vm start web
```

Omitting the profile failed placement. The key alone gives no offline SSH
transport. A separate VZ test provided a locally built ARM64 agent via a data
disk and NoCloud. SSH verified the same host key and file after a cold restart.
The Mac package does not install the agent.

Delegated public-only pulls on Mac fail closed because local network discovery
reads Linux `/proc` files. Use an authorized local import or a ready image.

VZ pull and HVF local import both matched the 3 GiB RAW digest before two
offline EFI boots with distinct boot IDs, stable root UUID and disk serial,
and a persisted file. APFS reported 1,129.75 MiB for the admitted RAW and
1,223.75 MiB for the writable root before boot. These files may share blocks.
The initial Mac worker-only run took 16.17 s wall and 15.79 s CPU with
7.06 MiB peak RSS. The helper added about 3.1 MiB to the package. Both hosts
embedded the same 48,499-byte Wasm module.

## Reproduce the checks

Native Linux checks require `close_range` and seccomp.

```sh
cargo test --locked -p roost-sandbox --test worker
cargo test --locked -p roostd --test image_worker
```

Build the guest and check the package. Use an unprivileged login on Darwin.

```sh
CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --locked --release \
  -p roost-image-codec-guest --target wasm32-unknown-unknown --target-dir target
export ROOST_IMAGE_WORKER_GUEST="$PWD/target/wasm32-unknown-unknown/release/roost_image_codec_guest.wasm"
cargo test --locked -p roost-image-worker --features wasmi-image-worker
node=$(nix build --option builders '' --option post-build-hook '' \
  --no-link --print-out-paths .#roost-node-wasmi-images)
ROOST_WASMI_PACKAGED_DAEMON="$node/bin/roostd" cargo test --locked \
  -p roost-storage --features wasmi-image-worker --lib \
  the_packaged_interpreter_passes_the_startup_probe -- --ignored
```

For each Linux package, import the pinned QCOW2 as `debian` on a fresh node.
Run `roost image convert debian --format raw --as raw`, then
`roost image export raw debian.raw`. Check the digest against the test's `RAW_SHA`.

For Mac tests, follow the [lab setup](macos-lab.md#run-the-end-to-end-tests).
Link the packaged `roost` and `roostd` into `ROOST_BIN_DIR` to preserve helper
discovery. [HVF](macos-lab.md#test-both-efi-backends) needs signed QEMU, matching
EFI firmware, and a login-owned, single-link `debian-arm64.qcow2` fixture.

* With the opt-in node run `just e2e macos --features wasmi-image-worker image_worker::`.
* With the stock node run `just e2e macos image_worker::` to verify refusal.
