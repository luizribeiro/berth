# What only tests and developers build, and nobody installs. Build one with
# `nix build .#testPackages.<name>`. flake-parts does not merge a group that two modules define, so
# all of it has to be in this file.
{ self, ... }:
{
  perSystem =
    {
      config,
      lib,
      pkgs,
      roostBuild,
      ...
    }:
    let
      inherit (pkgs.stdenv.hostPlatform) isLinux system;
      # The packages that people install take much longer to build.
      fast = name: config.packages.${name}.override { profile = "release"; };
      only = pkgs.callPackage ./bundle/only.nix { };
      emulator = pkgs.callPackage ./bundle/qemu.nix { tcg = true; };
    in
    {
      legacyPackages.testPackages = {
        roost = fast "roost";
        roost-node = fast "roost-node";
      }
      // lib.optionalAttrs isLinux {
        roost-os = fast "roost-os";
        # The client for tests, which can be made to end at a certain step.
        roost-failpoints = roostBuild {
          crates = [ "roost" ];
          features = [ "roost/failpoints" ];
          pname = "roost-failpoints";
          meta.mainProgram = "roost";
        };
        roost-qemu-tcg = only "roost-qemu-tcg" emulator [ emulator.meta.mainProgram ];
        # The image contains the client, and end-to-end tests must not wait for the slow one.
        roost-guest-image = self.lib.mkGuestImage {
          inherit system;
          modules = [ { services.roost-guest.clientPackage = fast "roost"; } ];
        };
        # `just fixtures` looks for every name in this group.
        inherit (config.packages) roost-bundle;
      }
      // lib.optionalAttrs (system == "x86_64-linux") {
        # An independent reader of the seeds that roost writes.
        inherit (pkgs) xorriso;
        debian-cloud-image = pkgs.fetchurl {
          url = "https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2";
          sha256 = "439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369";
        };
        fedora-cloud-image = pkgs.fetchurl {
          url = "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2";
          sha256 = "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0";
        };
        # Arch deletes an image after about three months.
        arch-cloud-image = pkgs.fetchurl {
          url = "https://geo.mirror.pkgbuild.com/images/v20261215.640028/Arch-Linux-x86_64-cloudimg-20261215.640028.qcow2";
          sha256 = "3de1de012f79d1a1f7b06be245563f37074f02502361016419e3dcb35e64cb29";
        };
        alpine-cloud-image = pkgs.fetchurl {
          url = "https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/cloud/alpine-3.25.1-x86_64-cloudinit-r0.qcow2";
          sha512 = "4d63904efaf98fa2ac46b15a5ba5260e961e8638c328705ff410aa7246211d4c68c91b736d2a442b562cf3521ea7428b107a08d97b7de60db2610db8fd5bf641";
        };
        # Lets the driver of NixOS tests run commands in it.
        appliance-image-test = config.packages.appliance-image.variant [
          ./appliance/test-image.nix
          (import ./tests/lib/appliance-programs.nix {
            inherit pkgs;
            roost = {
              inherit (config) packages;
              inherit (config.legacyPackages) testPackages;
            };
          })
        ];
      };
    };
}
