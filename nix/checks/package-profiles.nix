# People install distribution builds and tests use fast ones. This only evaluates, because building
# the distribution packages is too slow for a check.
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  inherit (roost) packages testPackages;
  programs = [
    "roost"
    "roost-node"
    "roost-os"
  ];
  nixos =
    (import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = null;
      modules = [
        roost.nixosModules.roost-appliance
        roost.nixosModules.roost-guest
        { nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system; }
      ];
    }).config;
in
assert lib.all (name: packages.${name}.CARGO_PROFILE == "dist") programs;
assert lib.all (name: testPackages.${name}.CARGO_PROFILE == "release") programs;
assert
  packages.default.paths == map toString [
    packages.roost
    packages.roost-node
  ];
assert packages.default.meta.mainProgram == "roost";
assert nixos.services.roost.package == packages.roost-node;
assert nixos.services.roost.clientPackage == packages.roost;
assert nixos.services.roost-guest.clientPackage == packages.roost;
assert nixos.roost.appliance.package == packages.roost-os;
pkgs.emptyFile
