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
  };
}
