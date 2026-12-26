# The appliance as disk images.
{ inputs, self, ... }:
{
  flake.nixosModules.berth-appliance = {
    imports = [
      self.nixosModules.berth
      ./appliance
    ];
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

      programsForTests = import ./tests/lib/programs.nix {
        inherit pkgs;
        berth = config;
      };
    in
    {
      checks = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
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
