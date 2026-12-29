# A module with the programs of a node for tests. The ones that are shipped take much longer to
# build.
{ pkgs, roost }:
{
  imports = [ ./emulator.nix ];
  services.roost = {
    package = roost.testPackages.roost-node;
    clientPackage = roost.testPackages.roost;
    bundle = import ./bundle.nix { inherit pkgs roost; };
  };
}
