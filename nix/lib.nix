# `lib` of this flake: objects of Roost as values, checked by the types of the API.
{
  inputs,
  lib,
  self,
  ...
}:
let
  generated = import ./generated/options.nix { inherit lib; };
  evaluate = options: config: (lib.evalModules { modules = [ { inherit options config; } ]; }).config;
in
{
  flake.lib = {
    # The spec of a VM as JSON, for `roost vm create --file`:
    #
    #   pkgs.writeText "web.json" (roost.lib.mkVm { disks.root.source.image = "debian"; })
    mkVm =
      vm:
      builtins.toJSON
        (evaluate { vm = lib.mkOption { type = generated.types.VmSpec; }; } { inherit vm; }).vm;

    # A manifest as JSON, for `roost apply --file`. It takes the objects of `services.roost`, and
    # `fleet.signedChanges` as `signedChanges`.
    mkManifest = manifest: builtins.toJSON (evaluate generated.options manifest);

    mkGuestImage = import ./guest/image.nix {
      inherit (inputs) nixpkgs;
      guestModule = self.nixosModules.roost-guest;
    };
  };
}
