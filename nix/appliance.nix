# The appliance as disk images, and programs that run it in QEMU.
{ inputs, self, ... }:
{
  flake.nixosModules = rec {
    roost-appliance =
      { lib, pkgs, ... }:
      {
        imports = [
          self.nixosModules.roost
          ./appliance
        ];
        berth.appliance = {
          package = lib.mkDefault (
            self.packages.${pkgs.stdenv.hostPlatform.system}.roost-os.override { profile = "dist"; }
          );
          sources = {
            berth = lib.mkDefault self.lastModified;
            nixpkgs = lib.mkDefault inputs.nixpkgs.lastModified;
          };
        };
      };
    berth-appliance = roost-appliance;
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
              self.nixosModules.roost-appliance
              {
                nixpkgs.pkgs = pkgs;
                system.image.version = lib.mkDefault (lib.importTOML ../Cargo.toml).workspace.package.version;
              }
            ]
            ++ modules;
          };
          inherit (system) config;
          inherit (config.system.build) image;
          built = image.overrideAttrs {
            passthru = {
              inherit config;
              file = "${image}/${config.image.filePath}";
              # What `berth node update` takes.
              update = import ./appliance/update.nix {
                inherit pkgs;
                image = built;
              };
              variant = more: build (modules ++ more);
            };
          };
        in
        built;

      programsForTests = {
        imports = [
          (import ./tests/lib/programs.nix {
            inherit pkgs;
            berth = config;
          })
        ];
        berth.appliance = {
          package = config.packages.berth-os;
          # The same for every commit, so that only what changes an image builds it again.
          sources = {
            berth = 2;
            nixpkgs = 2;
          };
        };
      };

      programs =
        pkgs.runCommand "berth-demo"
          {
            nativeBuildInputs = [
              pkgs.mypy
              pkgs.python3
              pkgs.ruff
            ];
          }
          ''
            cp --recursive ${./demo} $out
            cd $out
            ruff check --no-cache --line-length 100 --select E,F,I,B,UP .
            ruff format --no-cache --line-length 100 --check --diff .
            mypy --strict --cache-dir /dev/null .
            HOME=$TMPDIR BERTH_APPLIANCE_IMAGE= PYTHONDONTWRITEBYTECODE=1 python3 -m unittest
          '';
      program =
        name: runtimeInputs: env:
        pkgs.writeShellApplication {
          inherit name;
          runtimeInputs = [
            pkgs.python3
            pkgs.qemu_kvm
            config.packages.berth
          ]
          ++ runtimeInputs;
          runtimeEnv = {
            BERTH_OVMF_CODE = pkgs.OVMF.firmware;
            BERTH_OVMF_VARS = pkgs.OVMF.variables;
          }
          // env;
          text = ''
            exec python3 ${programs}/${lib.replaceStrings [ "-" ] [ "_" ] name}.py "$@"
          '';
          meta.description = "Try the appliance in QEMU";
        };
    in
    {
      checks = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        appliance-seed = import ./appliance/seed-check.nix {
          inherit pkgs;
          inherit (config.packages) berth berth-os;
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
        appliance-update = config.packages.appliance-image.update;
        appliance-vm = program "appliance-vm" [ pkgs.openssl ] {
          BERTH_APPLIANCE_IMAGE = config.packages.appliance-image.file;
        };
        fleet-demo = program "fleet-demo" [ config.packages.berth-node ] {
          BERTH_APPLIANCE_IMAGE = config.packages.appliance-image.file;
          BERTH_DEBIAN_IMAGE = config.packages.debian-cloud-image;
        };
      };
    };
}
