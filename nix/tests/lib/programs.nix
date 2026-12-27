# A module with the programs of a node for tests. The ones that are shipped take much longer to
# build.
{ pkgs, roost }:
{
  imports = [ ./emulator.nix ];
  services.roost = {
    package = roost.packages.roost-node;
    clientPackage = roost.packages.roost;
    bundle = import ./bundle.nix { inherit pkgs roost; };
  };
}
