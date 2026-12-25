{ lib, ... }:
{
  imports = [
    ./node.nix
    ./resources.nix
  ];

  options.services.berth = {
    enable = lib.mkEnableOption "berth, a virtualization platform";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The daemon and its helpers.";
    };
    clientPackage = lib.mkOption {
      type = lib.types.package;
      description = "The `berth` command.";
    };
    bundle = lib.mkOption {
      type = lib.types.package;
      description = ''
        The file that lists QEMU, its firmware and the other programs that VMs run with. A VM keeps
        the ones that it was last configured with until it is restarted with newer ones.
      '';
    };
  };
}
