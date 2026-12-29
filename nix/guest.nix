{ self, ... }:
{
  flake.nixosModules = {
    roost-guest =
      { lib, pkgs, ... }:
      let
        packages = self.packages.${pkgs.stdenv.hostPlatform.system};
      in
      {
        key = "roost#nixosModules.roost-guest";
        imports = [ ./guest ];
        services.roost-guest = {
          package = lib.mkDefault packages.roost-agent;
          clientPackage = lib.mkDefault packages.roost;
        };
      };
  };

  perSystem =
    {
      lib,
      pkgs,
      ...
    }:
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        roost-guest-image = self.lib.mkGuestImage { inherit (pkgs.stdenv.hostPlatform) system; };
      };
    };
}
