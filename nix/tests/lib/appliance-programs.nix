# A module with the programs of an appliance for tests.
{ pkgs, roost }:
{
  imports = [ (import ./programs.nix { inherit pkgs roost; }) ];
  roost.appliance = {
    package = roost.testPackages.roost-os;
    # The same for every commit, so that only what changes an image builds it again.
    sources = {
      roost = 2;
      nixpkgs = 2;
    };
  };
}
