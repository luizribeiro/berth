{ self, ... }:
{
  flake.nixosModules = rec {
    roost =
      { lib, pkgs, ... }:
      let
        packages = self.packages.${pkgs.stdenv.hostPlatform.system};
      in
      {
        # The appliance can import this module even if the consumer imported the legacy name.
        key = "berth#nixosModules.berth";
        imports = [ ./module ];
        services.roost = {
          package = lib.mkDefault packages.roost-node-dist;
          clientPackage = lib.mkDefault packages.roost-dist;
          bundle = lib.mkDefault packages.roost-bundle;
        };
      };
    berth = roost;
  };
}
