# Roost on Apple Silicon with Nix

The Darwin `roost-node` package includes `roostd`, `roost-vmm-proxy`,
`roost-archive`, `roost-vz` and `roost-image-worker`. Only `roost-vz` needs the
virtualization entitlement. The build signs it ad hoc with `rcodesign`
after stripping it. The client is the separate `roost` package. The
module defaults to both. The standard node package supplies the ARM64 Linux
[guest agent](guest-agent.md) to the generated bundle. VZ can install it on
supported cloud images at first boot, even offline. If you supply your own
bundle, keep its `guest-agent` entry for that behavior.

Keep the archive worker beside the proxy. The node still checks whether
backup and restore are supported before using the worker.

Image pull, import and conversion need Apple Silicon, Darwin 27
(`uname -r`) and an image worker that passes the check `roostd` runs at
startup. Keep the node package intact, with `roost-image-worker` as a real
file beside the real `roostd`. Do not move or symlink the worker. Without
these the node still runs, and blank volumes, existing volumes and direct
kernel boot remain available.

## Check the build

From the repository root on an Apple Silicon Mac, inspect the plan first.
The Swift toolchain can require a large build on a cold cache. The following
commands assume the dependencies are cached locally. They leave services alone.

```sh
nix build --offline --option builders '' --option post-build-hook '' \
  --no-write-lock-file --dry-run .#roost .#roost-node
nix build --offline --option builders '' --option post-build-hook '' \
  --no-write-lock-file --no-link .#checks.aarch64-darwin.roost-darwin-module
NIXFLAGS='--offline --option builders "" --option post-build-hook ""' just dist-check
```

The distribution check scans both packages for public relay addresses and
test-only controls. On the Mac it also checks the versions and signatures
and runs the VZ probe using `jq` from the development shell.
Expect `com.apple.security.virtualization` to be true and the probe to
report CPU and memory limits. The module check tests the command line and
generated bundles with disposable fixture paths. It also rejects incomplete
firmware settings, duplicate backends and overlong socket paths.

## Evaluate the user agent

The flake exports `darwinModules.roost`. In a nix-darwin configuration with
the private Roost checkout as a flake input called `roost`, include this
module and replace the example user and paths. The primary user must own
the private state directory. The daemon prepares a short private runtime
directory for the login user. Use a new instance with its own state and sockets.

```nix
{
  imports = [ roost.darwinModules.roost ];
  system.primaryUser = "example";
  services.roost = {
    enable = true;
    instance = "lab";
    stateHome = "/Users/example/.local/state";
    kernel = "/Users/example/guests/arm64/Image";
    initrd = "/Users/example/guests/arm64/initrd";
  };
}
```

Evaluate the generated plist in that configuration's flake, replacing
`example` with its configuration name. This command does not load the job.

```sh
nix eval --offline --option builders '' --option post-build-hook '' \
  --no-write-lock-file --raw \
  '.#darwinConfigurations.example.config.environment.userLaunchAgents."org.roost.nix.lab.plist".text'
```

The module defines two LaunchAgents in the primary user’s session. The first runs
`roostd --backend vz` by default. nix-darwin owns this job. Reserve
`roost local start` and `roost local stop` for separately managed instances.
To address this agent from the client once it is running, use

```sh
unset ROOST_CONTEXT ROOST_RELAY_ONLY XDG_RUNTIME_DIR
export ROOST_INSTANCE=lab
roost node list
```

If you already use a custom runtime directory, keep
`services.roost.runtimeDir` set to that absolute path and export it as
`XDG_RUNTIME_DIR` in the client shell. Both LaunchAgents receive the
same override. Changing it can leave running guests on the previous sockets.

The module writes a runtime bundle to the Nix store. Keep secrets out of
its options. Give the kernel and initramfs as a pair for direct Linux boot.
Omit both for an EFI-only bundle. Use immutable paths and keep the relevant
store generations while VMs depend on them. Roost pins the bundle text, so
replacing files at the same paths can silently change what guests boot.

## Declare the node and resources

The second agent runs `roost apply` with the Nix manager. NixOS and
nix-darwin import the same node options, generated resource schema, manifest
builder and pruning policy. Both accept the following declarations.

```nix
services.roost = {
  node.limits.vm.memoryMib = 4096;
  volumes.data.spec.size = 8;
  prune = false;
};
```

The Mac daemon and its helpers read the same immutable node configuration.
The apply agent targets the named local instance and verifies its configured
manifest path before changing the ledger. A startup mismatch triggers a
launchd retry. Each instance keeps its ledger under its own state directory.
Keep runtime and state directories private and separate. The private user
socket cannot grant access to additional local users. Leave `node.localAdmins`
empty on Darwin. A node joining a fleet uses `node.fleet.joinTokenFile`
pointing to an external file. Declare shared policy on the home node.

The default `prune = true` removes declarations managed by Nix according to
their removal policies. Review those policies before switching generations.
Rolling back a configuration does not restore discarded disk contents.

## Configure QEMU with HVF

`services.roost.backends` is an ordered list. Earlier backends win ties
when placing a new VM. The example below requests VZ first and QEMU
second. Supply an ARM64 QEMU binary signed for Hypervisor.framework and
matching 64 MiB EDK2 firmware images together. Use a networkless ARM64
EFI guest for HVF.

```nix
services.roost = {
  backends = [ "vz" "qemu" ];
  qemu = "/opt/roost/bin/qemu-system-aarch64";
  ovmfCode = "/opt/roost/firmware/code.fd";
  ovmfVars = "/opt/roost/firmware/vars.fd";
};
```

The module passes `vz,qemu` as one argument to `--backend`. The running
node probes the installed binaries and reports which guests it can run.
See the [RC2 status](experiments/macos-rc2.md) for current limitations.

## Verify a deployment

Inspect both generated jobs before activation. Once the user session is
running, check `roost node capabilities`, the expected backend order and
the declared resources in the intended instance. Keep the previous Nix
generation and its runtime paths available until you have tested a cold
restart. Before rollback, stop affected guests and preserve offline state
and disk copies together.

On ferrum, the generated jobs passed evaluation and separate disposable
jobs exercised convergence and retries. Full nix-darwin activation and
GUI login remain untested. See [deployment evidence](experiments/macos-rc2.md#user-configuration-and-convergence)
and [the manual lab](experiments/macos-lab.md#try-a-disposable-instance-by-hand).
