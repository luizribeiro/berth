{ pkgs, roost }:
let
  inherit (pkgs) lib;
  outputs = roost.packages // roost.apps;
  guides = lib.filesystem.listFilesRecursive ../../docs/guide;
  pages = lib.filesystem.listFilesRecursive ../../website/src/pages;
  valid =
    file:
    let
      matches = builtins.split "[.]#([a-zA-Z0-9_-]+)" (builtins.readFile file);
      names = lib.concatLists (builtins.filter builtins.isList matches);
    in
    lib.all (
      name: builtins.hasAttr name outputs || throw "${toString file} names unknown package or app ${name}"
    ) names;
in
# The appliance examples require x86 Linux.
assert pkgs.stdenv.hostPlatform.system != "x86_64-linux" || lib.all valid (guides ++ pages);
pkgs.emptyFile
