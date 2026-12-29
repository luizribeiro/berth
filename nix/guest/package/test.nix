# What a package goes through in a distribution of its format: the setup disk of a new VM, an
# update and a removal through the agent itself, restarts, and the installer of a release.
#
# Nix builds without a network, so a guest that installs something from the internet fails here.
{
  image,
  package,
  # How the package manager updates to the file `update`, removes the package, and tells what it
  # still knows about the package.
  update,
  remove,
  installed,
}:
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  packages = roost.packages.roost-guest-agent-packages;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
in
{
  name = "guest-package-${package}";
  nodes = { };
  testScript = ''
    config = ${
      builtins.toJSON {
        inherit
          image
          package
          update
          remove
          installed
          ;
        bundle = roost.packages.roost-bundle;
        setup = roost.packages.roost-guest-agent-setup;
        release = roost.packages.roost-guest-agent-release;
        # Another program, or nobody could see that it runs.
        newer = packages.override {
          version = "99.0.0";
          agent = pkgs.runCommand "newer-roost-agent" { inherit (packages.agent) meta; } ''
            install -D ${lib.getExe packages.agent} $out/bin/roost-agent
            echo newer >>$out/bin/roost-agent
          '';
        };
        # The one in the bundle has no network of its own.
        qemu = lib.getExe pkgs.qemu_kvm;
        qemu_img = lib.getExe' pkgs.qemu_kvm "qemu-img";
        xorriso = lib.getExe' pkgs.xorriso "xorriso";
        ssh = lib.getExe pkgs.openssh;
        own_key = keys.snakeOilPrivateKey;
        own_public_key = keys.snakeOilPublicKey;
        host_key = keys.snakeOilEd25519PrivateKey;
        host_public_key = keys.snakeOilEd25519PublicKey;
      }
    }
    ${builtins.readFile ./test.py}'';
}
