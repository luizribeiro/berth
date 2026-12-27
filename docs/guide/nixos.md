---
title: Run a node on NixOS
description: Enable the host service, declare a VM in Nix, and inspect the changes applied during a system switch.
---

Start with a standalone x86_64 NixOS host. You'll need hardware virtualization, a working system flake and permission to rebuild.

The NixOS module runs Roost as a system service and builds a [manifest](/docs/declarative/) from your configuration. Each VM gets its own account. You can also create VMs with the CLI.

## Enable the node

Grant a local administrator full control of the node and cap new VMs at 16 GiB each. Run `id -u` as that administrator and replace `1000` with the result.

The module applies changes at boot and on each switch. By default, it [deletes objects you stop declaring](#review-removals), including during a rollback. Check what it manages before switching.

Add `inputs.berth.url = "github:luizribeiro/berth";` to your flake. Include `berth` in the arguments to `outputs` and add these entries to the existing host's `modules` list.

```nix
berth.nixosModules.berth
{
  services.berth = {
    enable = true;
    node.localAdmins = [ 1000 ];
    node.limits.vm.memoryMib = 16384;
  };
}
```

### Choose a name before the first start

To override the hostname, set `services.berth.node.name` before first start. Later changes have no effect.

For [fleet access](/docs/fleet/), set `services.berth.node.listen.iroh` to a stable UDP address. `services.berth.openFirewall` opens that port. A local administrator's numeric user ID applies on this host. Fleet users have their own [permissions](/docs/access/).

To join, put the invite outside the Nix store in a file readable by the `berth` user. Set `services.berth.node.fleet.joinTokenFile` to that runtime path as a string. Use `node.fleet.hostHints` for relay addresses when public DNS isn't available. See [NixOS options](/docs/reference/nixos/) for the full list.

Switch your NixOS configuration as usual. In a shell with no user instance or fleet context selected, run `berth node list`.

## Declare a VM

The Nix store is readable by other users on the host. Keep private keys, invites and other secrets out of these options, including cloud-init data.

Add an image and a VM under `services.berth`.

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
berth vm show nix-builder
```

A manually stopped VM stays stopped. If a running VM needs a restart to apply a setting, `vms.nix-builder.restart = "apply";` lets the service restart it during the switch.

## Review removals

By default, the module stops and deletes a VM you remove from Nix, keeping its disks as volumes. Set `spec.protected = true` to prevent deletion or `onRemove = "release"` to leave the VM under manual control.

To keep objects when their declarations disappear, set `services.berth.prune = false;`. See [the manifest guide](/docs/declarative/) for how managers work.

## Build a guest image

To include the [guest agent](/docs/guest-agent/) in a NixOS guest, import `berth.nixosModules.berth-guest` and set `services.berth-guest.enable = true;`. To try an image with the agent built in, use an x86_64 Linux builder with Nix, your [SSH public key](/docs/start/#boot-and-log-in) and the CLI pointed at the new node.

```sh
nix build github:luizribeiro/berth#guest-image --out-link nixos.qcow2
berth image import nixos nixos.qcow2
berth vm create box --image nixos --cpus 1 --memory 1G --disk 8G \
  --ssh-key ~/.ssh/id_ed25519.pub
```
