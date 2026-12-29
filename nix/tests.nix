# Files in nix/tests/ and nix/checks/ need no registration. Each is a function of `pkgs` and
# `roost`, this flake's own outputs for the system. Programs come from `roost.testPackages` if it has
# them, because those in `roost.packages` take much longer to build.
{ self, ... }:
{
  perSystem =
    { lib, pkgs, ... }:
    let
      inherit (pkgs.stdenv.hostPlatform) system;
      roost = {
        packages = self.packages.${system};
        apps = self.apps.${system};
        inherit (self.legacyPackages.${system}) testPackages;
        inherit (self) lib nixosModules;
      };
      discover =
        dir: build:
        lib.optionalAttrs (pkgs.stdenv.hostPlatform.isLinux && builtins.pathExists dir) (
          lib.mapAttrs' (
            file: _: lib.nameValuePair (lib.removeSuffix ".nix" file) (build (import (dir + "/${file}")))
          ) (lib.filterAttrs (file: _: lib.hasSuffix ".nix" file) (builtins.readDir dir))
        );
    in
    {
      # Not in `checks`: they need KVM and take minutes. Run one with `just vm <name>`.
      legacyPackages.vmTests = discover ./tests (
        test:
        pkgs.testers.runNixOSTest (test {
          inherit pkgs roost;
        })
      );
      checks = discover ./checks (check: check { inherit pkgs roost; });
    };
}
