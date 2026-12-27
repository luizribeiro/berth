{ self, ... }:
{
  flake.nixosModules = {
    roost =
      { lib, pkgs, ... }:
      let
        packages = self.packages.${pkgs.stdenv.hostPlatform.system};
      in
      {
        # Consumers can import both this module and the appliance, which also imports it.
        key = "roost#nixosModules.roost";
        imports = [ ./module ];
        services.roost = {
          package = lib.mkDefault packages.roost-node-dist;
          clientPackage = lib.mkDefault packages.roost-dist;
          bundle = lib.mkDefault packages.roost-bundle;
        };
      };
  };
}
