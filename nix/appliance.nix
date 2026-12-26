# The appliance as disk images.
{ inputs, self, ... }:
{
  flake.nixosModules.berth-appliance =
    { lib, pkgs, ... }:
    {
      imports = [
        self.nixosModules.berth
        ./appliance
      ];
      berth.appliance.package = lib.mkDefault (
        self.packages.${pkgs.stdenv.hostPlatform.system}.berth-os.override { profile = "dist"; }
      );
    };

  perSystem =
    {
      config,
      lib,
      pkgs,
      ...
    }:
    let
      build =
        modules:
        let
          system = inputs.nixpkgs.lib.nixosSystem {
            modules = [
              self.nixosModules.berth-appliance
              {
                nixpkgs.pkgs = pkgs;
                system.image.version = (lib.importTOML ../Cargo.toml).workspace.package.version;
              }
            ]
            ++ modules;
          };
          inherit (system) config;
          inherit (config.system.build) image;
        in
        image.overrideAttrs {
          passthru = {
            inherit config;
            file = "${image}/${config.image.filePath}";
            variant = more: build (modules ++ more);
          };
        };

      programsForTests = {
        imports = [
          (import ./tests/lib/programs.nix {
            inherit pkgs;
            berth = config;
          })
        ];
        berth.appliance.package = config.packages.berth-os;
      };
    in
    {
      checks = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        appliance-seed = import ./appliance/seed-check.nix {
          inherit pkgs;
          inherit (config.packages) berth-os;
        };
        appliance-own-disk = import ./appliance/own-disk-check.nix { inherit pkgs; };
      };

      packages = lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
        appliance-image = build [ ];
        # Lets the driver of NixOS tests run commands in it.
        appliance-image-test = build [
          ./appliance/test-image.nix
          programsForTests
        ];
      };
    };
}
