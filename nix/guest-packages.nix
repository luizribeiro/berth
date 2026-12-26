# The guest agent for distributions other than NixOS, which has a module.
{
  perSystem =
    {
      lib,
      pkgs,
      config,
      ...
    }:
    let
      inherit (pkgs.stdenv.hostPlatform) isLinux;
      # The packages and the targets of Rust have the name that `uname -m` prints.
      hostArch = pkgs.stdenv.hostPlatform.uname.processor;
      crossCompilers = {
        x86_64 = pkgs.pkgsCross.musl64.stdenv.cc;
        aarch64 = pkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc;
      };
      agentFor =
        arch:
        if arch == hostArch then
          config.packages.berth-agent
        else
          config.packages.berth-agent.override (native: {
            env =
              let
                target = "${arch}-unknown-linux-musl";
                inTarget = lib.replaceStrings [ "-" ] [ "_" ] target;
                compiler = lib.getExe' crossCompilers.${arch} "${target}-cc";
              in
              native.env
              // {
                CARGO_BUILD_TARGET = target;
                "CC_${inTarget}" = compiler;
                "CARGO_TARGET_${lib.toUpper inTarget}_LINKER" = compiler;
              };
          });
      packagesFor =
        arch:
        pkgs.callPackage ./guest/package {
          agent = agentFor arch;
          inherit arch version;
        };
      inherit (config.packages.berth-agent) version;
      installer = pkgs.callPackage ./guest/installer { inherit version; };
    in
    {
      packages = lib.optionalAttrs isLinux rec {
        guest-agent-packages = packagesFor hostArch;
        guest-agent-setup = installer.setup guest-agent-packages;
        guest-agent-release = installer.release (
          map packagesFor [
            "aarch64"
            "x86_64"
          ]
        );
      };
    };
}
