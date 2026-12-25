# `lib` of this flake: objects of berth as values, checked by the types of the API.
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
    # The spec of a VM as JSON, for `berth vm create --file`:
    #
    #   pkgs.writeText "web.json" (berth.lib.mkVm { disks.root.source.image = "debian"; })
    mkVm =
      vm:
      builtins.toJSON
        (evaluate { vm = lib.mkOption { type = generated.types.VmSpec; }; } { inherit vm; }).vm;

    # A manifest as JSON, for `berth apply --file`. It takes the objects of `services.berth`, and
    # `fleet.signedChanges` as `signedChanges`.
    mkManifest = manifest: builtins.toJSON (evaluate generated.options manifest);

    mkGuestImage = import ./guest/image.nix {
      inherit (inputs) nixpkgs;
      guestModule = self.nixosModules.berth-guest;
    };
  };
}
