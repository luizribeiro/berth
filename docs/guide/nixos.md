---
title: Run a node on NixOS
description: Enable the host service, declare a VM in Nix, and inspect the changes applied during a system switch.
---

The NixOS module runs Roost as a system service. Each VM gets its own account. You can still create VMs from the CLI alongside the ones you declare in Nix.

## Enable the node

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

Replace `1000` with the numeric user ID of a trusted administrator. Check it with `id -u` as that user. Anyone on this list can fully administer the node. The memory limit in this example caps each new VM at 16 GiB.

Switch your NixOS configuration as usual. In a shell with no user instance or fleet context selected, run `berth node list`.

## Declare a VM

Add the following attributes inside `services.berth`. They declare an image and a VM with two CPUs, 2 GiB of memory and a 10 GiB root disk.

```nix
images.debian = {
  source.url = "https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2";
  sha256 = "439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369";
  format = "qcow2";
};

vms.builder.spec = {
  cpu.vcpus = 2;
  memory.mib = 2048;
  disks.root = { source.image = "debian"; size = 10; };
};
```

The Nix store is readable by other users on the host. Keep private keys, invites and other secrets out of these options, including cloud-init data.

A switch writes `/etc/berth/manifest.json`. The `berth-converge` service applies it and retries failed changes. Check the result after switching.

```sh
journalctl -u berth-converge -b
berth vm show builder
```

A manually stopped VM stays stopped. If a running VM needs a restart to apply a setting, `vms.builder.restart = "apply";` lets the service restart it during the switch.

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
