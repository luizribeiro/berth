# A machine of a NixOS test that starts from an image of the appliance. Its own system never runs:
# the test gives it a disk in NIX_DISK_IMAGE and further devices in QEMU_OPTS.
{ lib, ... }:
{
  virtualisation = {
    cores = 2;
    memorySize = lib.mkDefault 2048;
    directBoot.enable = false;
    mountHostNixStore = false;
    sharedDirectories = lib.mkForce { };
    fileSystems = lib.mkForce { "/".fsType = "tmpfs"; };
    useEFIBoot = true;
    # The nodes run guests of their own.
    qemu.options = [ "-cpu host" ];
  };
}
