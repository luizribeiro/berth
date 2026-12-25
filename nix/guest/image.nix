# Builds the disk image of a NixOS guest, a qcow2 file:
#
#   mkGuestImage { system = "x86_64-linux"; modules = [ { services.nginx.enable = true; } ]; }
{ nixpkgs, guestModule }:
{
  system,
  name ? "berth-guest",
  modules ? [ ],
}:
let
  nixos = nixpkgs.lib.nixosSystem {
    modules = [
      guestModule
      ./system.nix
      { nixpkgs.hostPlatform = system; }
    ]
    ++ modules;
  };
  inherit (nixos) config pkgs;
in
pkgs.runCommand "${name}.qcow2"
  {
    nativeBuildInputs = [ pkgs.buildPackages.qemu-utils ];
    passthru = { inherit config; };
  }
  ''
    qemu-img convert -f raw -O qcow2 -c \
      ${config.system.build.image}/${config.image.filePath} $out
  ''
