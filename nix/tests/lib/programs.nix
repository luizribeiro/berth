# A module with the programs of a node for tests. The ones that are shipped take much longer to
# build.
{ pkgs, berth }:
{
  imports = [ ./emulator.nix ];
  services.berth = {
    package = berth.packages.berth-node;
    clientPackage = berth.packages.berth;
    bundle = import ./bundle.nix { inherit pkgs berth; };
  };
}
