{ self, ... }:
{
  flake.nixosModules.berth =
    { lib, pkgs, ... }:
    let
      packages = self.packages.${pkgs.stdenv.hostPlatform.system};
    in
    {
      imports = [ ./module ];
      services.berth = {
        package = lib.mkDefault packages.berth-node-dist;
        clientPackage = lib.mkDefault packages.berth-dist;
        bundle = lib.mkDefault packages.berth-bundle;
      };
    };
}
