# The appliance as disk images, and programs that run it in QEMU.
#
# feature node.appliance: A machine that is nothing but a node, as an image to start from.
{ inputs, self, ... }:
{
  flake.nixosModules = {
    roost-appliance =
      { lib, pkgs, ... }:
      {
        imports = [
          self.nixosModules.roost
          ./appliance
        ];
        roost.appliance = {
          package = lib.mkDefault (
            self.packages.${pkgs.stdenv.hostPlatform.system}.roost-os.override { profile = "dist"; }
          );
          sources = {
            roost = lib.mkDefault self.lastModified;
            nixpkgs = lib.mkDefault inputs.nixpkgs.lastModified;
          };
        };
      };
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
              # What `roost node update` takes.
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
            roost = config;
          })
        ];
        roost.appliance = {
          package = config.packages.roost-os;
          # The same for every commit, so that only what changes an image builds it again.
          sources = {
            roost = 2;
            nixpkgs = 2;
          };
        };
      };

      programs =
        pkgs.runCommand "roost-demo"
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
            HOME=$TMPDIR ROOST_APPLIANCE_IMAGE= PYTHONDONTWRITEBYTECODE=1 python3 -m unittest
          '';
      program =
        name: runtimeInputs: env:
        pkgs.writeShellApplication {
          inherit name;
          runtimeInputs = [
            pkgs.python3
            pkgs.qemu_kvm
            config.packages.roost
          ]
          ++ runtimeInputs;
          runtimeEnv = {
            ROOST_OVMF_CODE = pkgs.OVMF.firmware;
            ROOST_OVMF_VARS = pkgs.OVMF.variables;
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
          inherit (config.packages) roost roost-os;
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
          ROOST_APPLIANCE_IMAGE = config.packages.appliance-image.file;
        };
        fleet-demo = program "fleet-demo" [ config.packages.roost-node ] {
          ROOST_APPLIANCE_IMAGE = config.packages.appliance-image.file;
          ROOST_DEBIAN_IMAGE = config.packages.debian-cloud-image;
        };
      };
    };
}
