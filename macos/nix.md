# Berth on Apple Silicon with Nix

The Darwin `berth-node` package builds `berthd`, `berth-vmm-proxy`,
`berth-archive` and `berth-vz` from this checkout. Only `berth-vz` needs the
virtualization entitlement. The build signs it ad hoc with `rcodesign`
after stripping it. The client is the separate `berth` package.

Keep the archive worker beside the proxy. The node still checks whether
backup and restore are supported before using the worker.

## Check the build

From the repository root on an Apple Silicon Mac, inspect the plan first.
The Swift toolchain can require a large build on a cold cache. The following
commands assume the dependencies are cached locally. They leave services alone.

```sh
nix build --offline --option builders '' --option post-build-hook '' \
  --no-write-lock-file --dry-run .#berth-node
nix build --offline --option builders '' --option post-build-hook '' \
  --no-write-lock-file --no-link .#checks.aarch64-darwin.berth-darwin-module
node=$(nix build --offline --option builders '' --option post-build-hook '' \
  --no-write-lock-file --no-link --print-out-paths .#berth-node)
(
  set -e
  for program in berthd berth-vmm-proxy berth-archive berth-vz; do
    test -x "$node/bin/$program"
    codesign --verify --strict "$node/bin/$program"
  done
)
codesign -d --entitlements - "$node/bin/berth-vz"
"$node/bin/berth-vz" probe
```

Expect `com.apple.security.virtualization` to be true and the probe to
report CPU and memory limits. The module check tests the command line and
generated bundles with disposable fixture paths. It also rejects incomplete
firmware settings, duplicate backends and overlong socket paths.

## Evaluate the user agent

The flake exports `darwinModules.berth`. In a nix-darwin configuration with
the private Berth checkout as a flake input called `berth`, include this
module and replace the example user and paths. The primary user must own
the private state and runtime directories. Keep the runtime path short.
Use a new instance with its own state and sockets.

```nix
{
  imports = [ berth.darwinModules.berth ];
  system.primaryUser = "example";
  services.berth = {
    enable = true;
    instance = "lab";
    stateHome = "/Users/example/.local/state";
    runtimeDir = "/Users/example/.run";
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
  '.#darwinConfigurations.example.config.environment.userLaunchAgents."org.berth.nix.lab.plist".text'
```

The module defines two LaunchAgents in the primary user’s session. The first runs
`berthd --backend vz` by default. nix-darwin owns this job. Reserve
`berthd user up` and `berthd user down` for separately managed instances.
To address this agent from the client once it is running, use

```sh
unset BERTH_CONTEXT BERTH_RELAY_ONLY
export BERTH_INSTANCE=lab
export XDG_STATE_HOME=/Users/example/.local/state
export XDG_RUNTIME_DIR=/Users/example/.run
berth node list
```

The module writes a runtime bundle to the Nix store. Keep secrets out of
its options. Give the kernel and initramfs as a pair for direct Linux boot.
Omit both for an EFI-only bundle. Use immutable paths and keep the relevant
store generations while VMs depend on them. Berth pins the bundle text, so
replacing files at the same paths can silently change what guests boot.

## Declare the node and resources

The second agent runs `berth apply` with the Nix manager. NixOS and
nix-darwin import the same node options, generated resource schema, manifest
builder and pruning policy. Both accept the following declarations.

```nix
services.berth = {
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

`services.berth.backends` is an ordered list. Earlier backends win ties
when placing a new VM. The example below requests VZ first and QEMU
second. Supply an ARM64 QEMU binary signed for Hypervisor.framework and
matching 64 MiB EDK2 firmware images together. Use a networkless ARM64
EFI guest for HVF.

```nix
services.berth = {
  backends = [ "vz" "qemu" ];
  qemu = "/opt/berth/bin/qemu-system-aarch64";
  ovmfCode = "/opt/berth/firmware/code.fd";
  ovmfVars = "/opt/berth/firmware/vars.fd";
};
```

The module passes `vz,qemu` as one argument to `--backend`. The running
node probes the installed binaries and reports which guests it can run.
See the [RC2 status](RC2.md) for current limitations.

### Verification on ferrum

A disposable launchd node booted Alpine Linux 3.25.1 on VZ, then on QEMU
11.1.2 with HVF, then back on VZ. Each stopped switch explicitly reset
EFI variables. The guest read the preceding boot's marker from the ext4
disk and kept its disk serial across all three boots.

The Nix checks evaluated the user agent, validated its plist and tested
both backend orders. No nix-darwin configuration was activated. The guest
test used a separate disposable instance with locally built binaries.
