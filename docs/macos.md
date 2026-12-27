# Run ARM64 Linux on Apple Silicon

Roost runs as your login user on macOS. One node can run guests on
Virtualization.framework (VZ) and QEMU with Hypervisor.framework (HVF)
at the same time. [Compare the backends](rc2-parity.md) before choosing
guest images, networking and storage. Use trusted guests and a private account. For a managed
instance follow the [nix-darwin guide](nix-darwin.md). The steps below
start a separate, disposable VZ instance with no guest network.

## Can I boot a distribution from the packaged CLI?

Yes. The daemon discovers the EFI-only VZ runtime and chooses a private socket
directory. Start with the route that fits your disk and package.

| What you have | Where to start |
| --- | --- |
| A Debian 13 ARM64 cloud image or its HTTPS URL | Follow [Boot Debian on a Mac](guide/mac-debian.md) with the opt-in `roost-node-wasmi-images` package. Check that `uname -r` starts with `27.`. |
| A bootable EFI volume in Roost | Use the [standard package and existing volume](guide/macos.md#use-an-existing-efi-volume). The standard package declines pull, import and conversion. |
| A trusted ARM64 kernel and initramfs | [Boot a temporary shell](#boot-a-disposable-guest) on VZ with the standard package. |

On a fresh login the Debian walkthrough uses `roostd user up` without a
custom bundle, XDG settings or boot files. It checks persistence in the boot
log. VZ also supports offline SSH with a separately installed guest agent.
The Mac package does not install that agent. QEMU/HVF needs a custom runtime
and has no agent channel. See the [hardware results](experiments/macos-rc2.md#debian-cloud-image-on-efi).

For managed jobs, the [nix-darwin module](nix-darwin.md) can generate a
custom bundle. The [Alpine guest lab](experiments/macos-lab.md#install-a-persistent-alpine-guest)
tests a persistent disk across boots and backend switches, then removes its VMs.

## Install and check the packages

Use a fresh terminal in a clean Git checkout at the agreed revision.
You need Nix flakes, Xcode Command Line Tools and `jq`. The helper targets macOS 13 and later.
Runtime checks on ferrum do not establish compatibility with every OS
version. Run outside a sandbox that hides virtualization support.

```sh
sysctl kern.hv_support
umask 077
base=$(mktemp -d /tmp/br.XXXXXXXX)
nix build --option builders '' --option post-build-hook '' --out-link "$base/client" '.#roost-dist'
nix build --option builders '' --option post-build-hook '' --out-link "$base/node" '.#roost-node-dist'
scripts/check-macos-dist "$base/client" "$base/node" 0.1.0-rc.2
```

Only for a pristine unpacked kit without Git metadata, use
`path:.#roost-dist` and `path:.#roost-node-dist` in those commands.
The `path:.` form copies the directory into the Nix store, including
private files, build output and guest data if present.

Expect `kern.hv_support: 1`, valid code signatures and a signed VZ probe
with CPU and memory limits. Stop on a failed check. For existing private
packages use the [ferrum verification procedure](experiments/macos-lab.md#check-the-private-packages-on-ferrum).

## Check the packaged node

Use a disposable login account with no existing default node or saved
fleet context. This package check starts no guest. It leaves the new
node’s persistent state in `~/.local/state/berth/default`.

```sh
(
  set -eu
  export PATH="$base/client/bin:$base/node/bin:$PATH"
  unset ROOST_CONTEXT ROOST_INSTANCE ROOST_BUNDLE ROOST_NODE_CONFIG ROOST_RELAY_ONLY
  unset BERTH_CONTEXT BERTH_INSTANCE BERTH_BUNDLE BERTH_NODE_CONFIG BERTH_RELAY_ONLY
  unset XDG_RUNTIME_DIR XDG_STATE_HOME
  export XDG_CONFIG_HOME="$base/check-config"
  state="$HOME/.local/state/berth/default"
  if [ -e "$state" ] || [ -L "$state" ]; then
    echo "Use a disposable login without an existing default instance" >&2
    exit 1
  fi
  roostd user up
  trap 'roostd user down' EXIT
  roost node capabilities
  roostop --once
)
```

Expect the local VZ offer to include EFI boot. On an account with a saved
context, `roost --instance default node capabilities` and
`roostop --instance default --once` select the local default instance.
The daemon puts sockets in a private directory under `/tmp`.
Explicit `XDG_RUNTIME_DIR`, `XDG_STATE_HOME` and `ROOST_BUNDLE` settings
take precedence. Keep the original settings when upgrading an existing
instance. Direct Linux boot and QEMU/HVF still require a custom bundle.

## Boot a disposable guest

Supply absolute paths in `kernel` and `busybox` for a trusted, uncompressed
ARM64 Linux Image and static ARM64 BusyBox. Keep these inputs outside
the source tree at immutable paths. See the
[guest requirements and tested inputs](experiments/macos-lab.md#probe-the-vz-helper).
The fixture opens a **root shell** on hvc0 and stores its root filesystem in RAM.
Only the attached blank data disk persists across boots.

```sh
: "${kernel:?Set kernel to the ARM64 Image}" "${busybox:?Set busybox to static ARM64 BusyBox}"
unset ROOST_CONTEXT ROOST_RELAY_ONLY ROOST_NODE_CONFIG ROOST_GUEST_AGENT
unset BERTH_CONTEXT BERTH_RELAY_ONLY BERTH_NODE_CONFIG BERTH_GUEST_AGENT
node=$(readlink "$base/node")
export PATH="$base/client/bin:$node/bin:$PATH"
scripts/macos/fixtures/initrd "$busybox" "$base/initrd"
export ROOST_BUNDLE="$base/bundle.toml"
cat >"$ROOST_BUNDLE" <<EOF_BUNDLE
vz = "$node/bin/roost-vz"
vmm-proxy = "$node/bin/roost-vmm-proxy"
kernel = "$kernel"
initrd = "$base/initrd"
EOF_BUNDLE
```

For a durable installation use separate, private state and runtime
directories outside temporary storage. Keep every bundle input available
at an immutable path. Roost pins the bundle text, so replacing a file
in place could change what an existing VM boots.

## Start a user node

For a debug build from the [guest lab](experiments/macos-lab.md#build-a-user-node),
keep that bundle, set `base=$(mktemp -d /tmp/br.XXXXXXXX)` and put
`$BERTH_BIN_DIR` first on PATH. Otherwise continue with the installed
packages above. Use this instance only for the disposable experiment.

```sh
unset ROOST_CONTEXT ROOST_RELAY_ONLY ROOST_NODE_CONFIG
unset BERTH_CONTEXT BERTH_RELAY_ONLY BERTH_NODE_CONFIG
export ROOST_INSTANCE=lab XDG_STATE_HOME="$base/state"
export XDG_RUNTIME_DIR="$base/run" XDG_CONFIG_HOME="$base/config"
roostd user up --backend vz
roostd user status
roost node capabilities
roost storage capabilities
```

Confirm the node offers VZ direct Linux boot. Then create the guest.

```sh
roost vm create arm --protected off -f - <<'JSON'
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
roost vm start arm
roost vm console arm
```

The fixture disables console echo. Type `uname -m` and expect `aarch64`.
Leave the console with Ctrl-] followed by a dot. Run the remaining commands
on the host. Check that `vm show` reports a paused VM before resuming.

```sh
roost vm pause arm
roost vm show arm
roost vm resume arm
roost vm stop arm --grace 10s
roost vm start arm
roost vm restart arm --grace 10s
roost vm log arm
```

## Shut down the lab

Only delete the disposable guest created above. The daemon and VM have
separate launchd jobs. Stopping just the daemon leaves running VMs alone.

```sh
roost vm stop arm --grace 10s
roost vm delete arm
roostd user down
roostd user status
```

Use `roostd user down --stop-vms` to stop all VMs in this instance too.
Mac user mode has no `--purge`. Check the printed status and keep the
instance directory if troubleshooting. Under
`$XDG_STATE_HOME/berth/$ROOST_INSTANCE`, look for `node.log` and
`vm/<id>/runner.log`. For foreground diagnostics with the daemon down,
use `roostd --backend vz`.

## Scope

* **Backend selection.** To enable both engines, follow the
  [EFI bundle instructions](experiments/macos-lab.md#test-both-efi-backends)
  and start a fresh instance with `roostd user up --backend vz,qemu`.
  Earlier backends win ties. At creation use `--backend` for a requirement
  or `--prefer-backend` for a preference. An existing VM keeps its pin.
  Use `roost vm compatibility NAME` to inspect possible targets.
* **Storage and portability.** Both engines boot ARM64 EFI from independent
  raw disks. With the [opt-in image worker](experiments/image-worker.md),
  `arm64-linux-v1` expands compatible QCOW2 images into independent raw disks.
  The [Alpine lab](experiments/macos-lab.md#install-a-persistent-alpine-guest)
  installs a persistent root through a guest. Read the
  [stopped switch checklist](rc2.md#testing-a-stopped-switch) before
  choosing `--profile arm64-linux-v1`. Switching requires explicit consent
  to lose firmware variables and a working fallback loader.
  [Mac backups](backups.md#back-up-a-mac-hosted-linux-guest) restore as a
  new VM on the original node with the same EFI layout.
* **Networking.** Leave `nics` empty for isolation. VZ NAT with
  `"nics": {"lan": {"reach": "all"}}` permits access to the host and LAN.
  Restricted reach and network forwards are unavailable. HVF guests are
  offline. A VZ guest built with an agent and vsock can use
  [temporary TCP connections](experiments/macos-lab.md#test-agent-tcp-access).
* **Lifecycle.** [Pause and resume](vm-lifecycle.md#pause-a-running-vm)
  require a running proxy with protocol 2.1 or later. Pausing retains
  guest memory in the VMM. User jobs require a login session. Host boot
  autostart, VZ live migration and macOS guests are unavailable.

See the [hardware log](experiments/macos-rc2.md) for tested configurations
and the [remaining checks](experiments/macos-rc2.md#interfaces-and-remaining-gates).
