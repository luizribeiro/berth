{ self, ... }:
{
  flake.nixosModules.berth =
    { lib, pkgs, ... }:
    let
      packages = self.packages.${pkgs.stdenv.hostPlatform.system};
    in
    {
      # So that it counts once for a system that also imports the appliance, which has it already.
      key = "berth#nixosModules.berth";
      imports = [ ./module ];
      services.berth = {
        package = lib.mkDefault packages.berth-node-dist;
        clientPackage = lib.mkDefault packages.berth-dist;
        bundle = lib.mkDefault packages.berth-bundle;
      };
    };
}
