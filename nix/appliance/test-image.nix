# The appliance with a shell for the driver of NixOS tests.
{
  config,
  lib,
  modulesPath,
  pkgs,
  ...
}:
{
  imports = [ "${modulesPath}/testing/test-instrumentation.nix" ];

  system.forbiddenDependenciesRegexes = lib.mkForce [ "perl" ];
  environment.systemPackages = lib.mkOverride 40 [
    config.services.berth.clientPackage
    config.systemd.package
    pkgs.bashInteractive
    pkgs.coreutils
    pkgs.gawk
    pkgs.gnugrep
    pkgs.iproute2
    pkgs.jq
    pkgs.lvm2.bin
    pkgs.util-linux
  ];
}
