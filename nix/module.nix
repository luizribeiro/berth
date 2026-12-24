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
        package = lib.mkDefault packages.berth-node;
        clientPackage = lib.mkDefault packages.berth;
      };
    };
}
