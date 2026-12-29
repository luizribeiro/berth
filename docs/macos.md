# Run ARM64 Linux on Apple Silicon

Roost runs as your login user on macOS. One node can run guests on
Virtualization.framework (VZ) and QEMU with Hypervisor.framework (HVF)
at the same time. [Compare the backends](rc2-parity.md) before choosing
guest images, networking and storage. Use trusted guests and a private account. For a managed
instance follow the [nix-darwin guide](nix-darwin.md). The steps below
start a separate, disposable VZ instance with no guest network.

## Can I boot a distribution from the packaged CLI?

Yes. The daemon discovers the EFI-only VZ runtime and chooses a private socket
directory. Start with the route that fits your disk.

| What you have | Where to start |
| --- | --- |
| A Debian 13 ARM64 cloud image or its HTTPS URL | Follow [Your first VM](guide/start.md) or [import a local file](guide/images.md#use-a-local-image). It needs Darwin 27, so check `uname -r`. |
| A bootable EFI volume in Roost | Use the [existing volume](guide/macos.md#use-an-existing-efi-volume). This needs no image pull, import or conversion. |
| A trusted ARM64 kernel and initramfs | [Boot a temporary shell](#boot-a-disposable-guest) on VZ. |

On a fresh login the Debian walkthrough's first command offers to start the
node, without a custom bundle, XDG settings or boot files. The standard VZ
bundle supplies the [guest agent](guest-agent.md) for offline SSH at first boot.
QEMU/HVF needs a custom runtime and has no agent channel. The
[optional boot check](guide/mac-debian.md) verifies disk persistence on a
separate VM using only the boot log. See the [hardware results](experiments/macos-rc2.md#debian-cloud-image-on-efi).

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
nix build --option builders '' --option post-build-hook '' --out-link "$base/client" '.#roost'
nix build --option builders '' --option post-build-hook '' --out-link "$base/node" '.#roost-node'
scripts/check-macos-dist "$base/client" "$base/node" 0.1.0-rc.2
```

Only for a pristine unpacked kit without Git metadata, use
`path:.#roost` and `path:.#roost-node` in those commands.
The `path:.` form copies the directory into the Nix store, including
private files, build output and guest data if present.

Expect `kern.hv_support: 1`, valid code signatures and a signed VZ probe
with CPU and memory limits. Stop on a failed check. For existing private
packages use the [ferrum verification procedure](experiments/macos-lab.md#check-the-private-packages-on-ferrum).

## Check the packaged node

Use a disposable login account with no existing default node or saved
fleet context. This package check starts no guest. It leaves the new
node’s persistent state in `~/.local/state/roost/default`.

```sh
(
  set -eu
  export PATH="$base/client/bin:$base/node/bin:$PATH"
  unset ROOST_CONTEXT ROOST_INSTANCE ROOST_BUNDLE ROOST_NODE_CONFIG ROOST_RELAY_ONLY
  unset XDG_RUNTIME_DIR XDG_STATE_HOME
  export XDG_CONFIG_HOME="$base/check-config"
  state="$HOME/.local/state/roost/default"
  if [ -e "$state" ] || [ -L "$state" ]; then
    echo "Use a disposable login without an existing default instance" >&2
    exit 1
  fi
  roost local start
  trap 'roost local stop' EXIT
  roost node capabilities
  roostop --once
)
```

Expect the local VZ offer to include EFI boot. On an account with a saved
context, `roost --context local node capabilities` and
`roostop --context local --once` select the local default instance.
The daemon puts sockets in a private directory under `/tmp`.
Explicit `XDG_RUNTIME_DIR`, `XDG_STATE_HOME` and `ROOST_BUNDLE` settings
take precedence. Direct Linux boot and QEMU/HVF still require a custom bundle.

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
`$ROOST_BIN_DIR` first on PATH. Otherwise continue with the installed
packages above. Use this instance only for the disposable experiment.

```sh
unset ROOST_CONTEXT ROOST_RELAY_ONLY ROOST_NODE_CONFIG
export ROOST_INSTANCE=lab XDG_STATE_HOME="$base/state"
export XDG_RUNTIME_DIR="$base/run" XDG_CONFIG_HOME="$base/config"
roost local start --instance lab --backend vz
roost local status --instance lab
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
roost local stop --instance lab
roost local status --instance lab
```

Use `roost local stop --instance lab --stop-vms` to stop all VMs in this instance too.
Mac user mode has no `--purge`. Check the printed status and keep the
instance directory if troubleshooting. Under
`$XDG_STATE_HOME/roost/$ROOST_INSTANCE`, look for `node.log` and
`vm/<id>/runner.log`. For foreground diagnostics with the daemon down,
use `roostd --backend vz`.

## Scope

* **Backend selection.** To enable both engines, follow the
  [EFI bundle instructions](experiments/macos-lab.md#test-both-efi-backends)
  and start a fresh instance with `roost local start --instance NAME --backend vz,qemu`.
  Earlier backends win ties. At creation use `--backend` for a requirement
  or `--prefer-backend` for a preference. An existing VM keeps its pin.
  Use `roost vm compatibility NAME` to inspect possible targets.
* **Storage and portability.** Both engines boot ARM64 EFI from independent
  raw disks. The node's [image worker](guide/mac-debian.md) expands compatible
  QCOW2 images automatically when you create a VM.
  The [Alpine lab](experiments/macos-lab.md#install-a-persistent-alpine-guest)
  installs a persistent root through a guest. Read the
  [requirements for changing backends](guide/portability.md#change-the-backend)
  before you create a VM that should switch. Switching requires explicit consent
  to lose firmware variables and a working fallback loader. A VM with the
  guest agent on VZ cannot switch to HVF.
  [Mac backups](backups.md#back-up-a-mac-hosted-linux-guest) restore as a
  new VM on the original node with the same EFI layout.
* **Networking.** A new image VM defaults to no network card. VZ NAT with
  `"nics": {"lan": {"reach": "all"}}` permits access to the host and LAN.
  Restricted reach and network forwards are unavailable. HVF guests are
  offline. VZ guests with the agent can use
  [temporary TCP connections](guide/networking.md#reach-a-guest-service-from-your-laptop).
* **Lifecycle.** [Pause and resume](vm-lifecycle.md#pause-a-running-vm)
  require a proxy that speaks the daemon’s exact protocol version. Pausing retains
  guest memory in the VMM. User jobs require a login session. Host boot
  autostart, VZ live migration and macOS guests are unavailable.

See the [hardware log](experiments/macos-rc2.md) for tested configurations
and the [remaining checks](experiments/macos-rc2.md#interfaces-and-remaining-gates).
