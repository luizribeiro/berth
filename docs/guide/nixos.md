---
title: Run a node on NixOS
description: Enable the host service, declare a VM in Nix, and inspect the changes applied during a system switch.
---

Start with a standalone x86_64 NixOS host. You'll need hardware virtualization, a working system flake and permission to rebuild.

The NixOS module runs Roost as a system service and builds a [manifest](/docs/declarative/) from your configuration. Each VM gets its own account. You can also create VMs with the CLI.

## Enable the node

Grant a local administrator full control of the node and cap new VMs at 16 GiB each. Run `id -u` as that administrator and replace `1000` with the result.

The module applies changes at boot and on each switch. By default, it [deletes objects you stop declaring](#review-removals), including during a rollback. Check what it manages before switching.

Add `inputs.roost.url = "path:/absolute/path/to/roost";` to your flake, substituting the path to a clean [Roost source checkout](/releases/). Include `roost` in the arguments to `outputs` and add these entries to the existing host's `modules` list.

```nix
roost.nixosModules.roost
{
  services.roost = {
    enable = true;
    node.localAdmins = [ 1000 ];
    node.limits.vm.memoryMib = 16384;
  };
}
```

### Choose a name before the first start

To override the hostname, set `services.roost.node.name` before first start. Later changes have no effect.

For [fleet access](/docs/fleet/), set `services.roost.node.listen.iroh` to a stable UDP address. `services.roost.openFirewall` opens that port. A local administrator's numeric user ID applies on this host. Fleet users have their own [permissions](/docs/access/).

To join, put the invite outside the Nix store in a file readable by the `berth` user. Set `services.roost.node.fleet.joinTokenFile` to that runtime path as a string. Use `node.fleet.hostHints` for relay addresses when public DNS isn't available. See [NixOS options](/docs/reference/nixos/) for the full list.

Switch your NixOS configuration as usual. On the host, check which [connection](/docs/connections/#switch-destinations) the CLI will use.

```sh
unset ROOST_INSTANCE ROOST_CONTEXT BERTH_INSTANCE BERTH_CONTEXT
roost context list
```

With no star next to a saved fleet, run `roost node list` to check the system daemon. If a fleet is selected, open a separate shell for this guide, repeat the `unset` command and set `export XDG_CONFIG_HOME="$(mktemp -d)"` before running `roost node list`. This keeps your usual fleet settings intact. Close that shell when you're done.

## Declare a VM

The Nix store is readable by other users on the host. Keep private keys, invites and other secrets out of these options, including cloud-init data.

Add an image and a VM under `services.roost`.

```nix
images.debian = {
  source.url = "https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2";
  sha256 = "439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369";
  format = "qcow2";
};

vms.nix-builder.spec = {
  cpu.vcpus = 2;
  memory.mib = 2048;
  disks.root = { source.image = "debian"; size = 10; };
};
```

A switch writes `/etc/berth/manifest.json`. The `berth-converge` service applies it and retries failed changes. Check the result after switching.

```sh
journalctl -u berth-converge -b
roost vm show nix-builder
```

A manually stopped VM stays stopped. If a running VM needs a restart to apply a setting, `vms.nix-builder.restart = "apply";` lets the service restart it during the switch.

## Review removals

By default, the module stops and deletes a VM you remove from Nix, keeping its disks as volumes. Set `spec.protected = true` to prevent deletion or `onRemove = "release"` to leave the VM under manual control.

To keep objects when their declarations disappear, set `services.roost.prune = false;`. See [the manifest guide](/docs/declarative/) for how managers work.

## Build a guest image

To include the [guest agent](/docs/guest-agent/) in a NixOS guest, import `roost.nixosModules.roost-guest` and set `services.roost-guest.enable = true;`. To try an image with the agent built in, use an x86_64 Linux builder with Nix, your [SSH public key](/docs/start/#boot-and-log-in) and the CLI pointed at the new node. Run these commands in the Roost checkout.

```sh
nix build .#roost-guest-image --out-link nixos.qcow2
roost image import nixos nixos.qcow2
roost vm create box --image nixos --cpus 1 --memory 1G --disk 8G \
  --ssh-key ~/.ssh/id_ed25519.pub
```
