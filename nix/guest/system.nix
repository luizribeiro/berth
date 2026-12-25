# The system in a guest image: boots by UEFI from the first virtio disk and fills it.
{
  config,
  lib,
  pkgs,
  modulesPath,
  ...
}:
let
  inherit (pkgs.stdenv.hostPlatform) efiArch isAarch64;
  rootLabel = "nixos";
in
{
  imports = [
    "${modulesPath}/image/repart.nix"
    "${modulesPath}/profiles/minimal.nix"
    "${modulesPath}/profiles/qemu-guest.nix"
  ];

  services.berth-guest.enable = true;

  # Changes come as a new image.
  nix.enable = lib.mkDefault false;
  system.switch.enable = lib.mkDefault false;
  system.disableInstallerTools = lib.mkDefault true;
  # Without these two, activation needs Perl.
  system.etc.overlay.enable = lib.mkDefault true;
  services.userborn.enable = lib.mkDefault true;

  networking = {
    # Left to the host, which sends the VM's name through the agent.
    hostName = lib.mkDefault "";
    useNetworkd = lib.mkDefault true;
  };
  # A VM without a network has booted, too.
  systemd.network.wait-online.enable = lib.mkDefault false;

  boot = {
    loader.grub.enable = false;
    kernelParams = [ "console=${if isAarch64 then "ttyAMA0" else "ttyS0"}" ];
    initrd.systemd.repart.enable = true;
  };

  systemd.repart.partitions.root.Type = "root";
  fileSystems."/" = {
    device = "/dev/disk/by-partlabel/${rootLabel}";
    fsType = "ext4";
    autoResize = true;
  };

  image.repart = {
    enable = true;
    name = "berth-guest";
    # Virtio disks have sectors of this size.
    sectorSize = 512;
    partitions = {
      esp = {
        contents = {
          "/EFI/BOOT/BOOT${lib.toUpper efiArch}.EFI".source =
            "${config.systemd.package}/lib/systemd/boot/efi/systemd-boot${efiArch}.efi";
          "/EFI/Linux/${config.system.boot.loader.ukiFile}".source =
            "${config.system.build.uki}/${config.system.boot.loader.ukiFile}";
        };
        repartConfig = {
          Type = "esp";
          Format = "vfat";
          SizeMinBytes = "128M";
        };
      };
      root = {
        storePaths = [ config.system.build.toplevel ];
        repartConfig = {
          Type = "root";
          Format = "ext4";
          Label = rootLabel;
          Minimize = "guess";
        };
      };
    };
  };

  system.stateVersion = lib.mkDefault lib.trivial.release;
}
