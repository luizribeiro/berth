---
title: Run a node on NixOS
description: Enable the host service, declare a VM in Nix, and inspect the changes applied during a system switch.
---

A [manifest](/docs/declarative/) describes the objects Roost manages for you. The NixOS module builds that file from your system configuration and runs Roost as a system service. Each VM gets its own account. You can still create VMs from the CLI alongside the ones you declare in Nix.

## Enable the node

This example grants one local account full control of the node and caps each new VM at 16 GiB of memory. Check the trusted administrator's numeric user ID with `id -u` as that user and use it in `node.localAdmins` in place of `1000`.

By default the module applies the configuration at boot and on each switch. It also [prunes removed declarations](#review-removals). Switching back to an older system can delete VMs that the older configuration doesn't mention. Check what it manages before switching.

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

Switch your NixOS configuration as usual. In a shell with no user instance or fleet context selected, run `berth node list`.

### Connect to other nodes

For [fleet access](/docs/fleet/), use `services.berth.node.name` and `services.berth.node.listen.iroh` to set a stable name and UDP address. `services.berth.openFirewall` opens that port. A local administrator's numeric user ID applies on this host. Fleet users have their own [permissions](/docs/access/).

To join, put the invite outside the Nix store in a file readable by the `berth` user. Set `services.berth.node.fleet.joinTokenFile` to that runtime path as a string. Use `node.fleet.hostHints` for relay addresses when public DNS isn't available. See [NixOS options](/docs/reference/nixos/) for the full list.

## Declare a VM

The Nix store is readable by other users on the host. Keep private keys, invites and other secrets out of these options, including cloud-init data.

Add the following attributes inside `services.berth`. They declare an image and a VM with two CPUs, 2 GiB of memory and a 10 GiB root disk.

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

With pruning enabled, rolling back a NixOS generation can remove objects that the older generation doesn't declare. The default action for a removed VM is to stop and delete it while keeping its disks as volumes. Explicitly setting `spec.protected = true` prevents deletion. Setting `onRemove = "release"` leaves the VM in your hands.

To keep objects when their declarations disappear, set `services.berth.prune = false;`. See [the manifest guide](/docs/declarative/) for how managers work.

## Build a guest image

For a NixOS guest, import `berth.nixosModules.berth-guest` in its configuration and set `services.berth-guest.enable = true;`. To try the project's small image with the agent already built in, run these commands on a machine with the CLI.

```sh
nix build github:luizribeiro/berth#guest-image --out-link nixos.qcow2
berth image import nixos nixos.qcow2
berth vm create box --image nixos --cpus 1 --memory 1G --disk 8G \
  --ssh-key ~/.ssh/id_ed25519.pub
```
