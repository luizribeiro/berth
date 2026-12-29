# NixOS has its own module. Other guests need an installer on the seed disk.
{
  perSystem =
    {
      lib,
      pkgs,
      roostBuild,
      ...
    }:
    let
      inherit (pkgs.stdenv.hostPlatform) isLinux;
      # Darwin's uname calls aarch64 "arm64". Packages use the guest's spelling.
      hostArch = pkgs.stdenv.hostPlatform.parsed.cpu.name;
      agentFor =
        arch:
        let
          cross = !isLinux || arch != hostArch;
          # Static, so the same executable runs in guests of any distribution.
          target = "${arch}-unknown-linux-musl";
          inTarget = lib.toUpper (lib.replaceStrings [ "-" ] [ "_" ] target);
          readelf = if isLinux then "readelf" else lib.getExe' pkgs.llvmPackages.llvm "llvm-readelf";
        in
        roostBuild {
          # roost-types pulls in BLAKE3's C intrinsics. A pure Rust build can use the linker
          # and static libc in our toolchain even on a Mac without a Linux SDK.
          crates = [ "roost-agent" ] ++ lib.optional cross "roost-types";
          features = lib.optional cross "blake3/pure";
          # The host workspace artifacts cannot be linked into a static guest binary.
          cargoArtifacts = null;
          env = {
            CARGO_BUILD_TARGET = target;
            CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "1";
            CARGO_PROFILE_RELEASE_LTO = "true";
            CARGO_PROFILE_RELEASE_OPT_LEVEL = "s";
            CARGO_PROFILE_RELEASE_PANIC = "abort";
            CARGO_PROFILE_RELEASE_STRIP = "true";
          }
          // lib.optionalAttrs cross {
            "CARGO_TARGET_${inTarget}_LINKER" = "rust-lld";
          };
          dontStrip = cross;
          postInstall = ''
            agent=$out/bin/roost-agent
            size=$(stat --format %s "$agent")
            if ((size > 4 * 1024 * 1024)); then
              echo "the agent has grown to $size bytes" >&2
              exit 1
            fi
            headers=$(${readelf} --program-headers "$agent")
            if grep --quiet INTERP <<<"$headers"; then
              echo "the agent needs a dynamic loader" >&2
              exit 1
            fi
          '';
          meta.mainProgram = "roost-agent";
        };
      packagesFor =
        arch:
        pkgs.callPackage ./guest/package {
          agent = agentFor arch;
          inherit arch version;
        };
      agent = agentFor hostArch;
      inherit (agent) version;
      packages = packagesFor hostArch;
      installer = pkgs.callPackage ./guest/installer { inherit version; };
    in
    {
      packages = {
        roost-guest-agent-packages = packages;
        roost-guest-agent-setup = installer.setup packages;
      }
      // lib.optionalAttrs isLinux {
        roost-agent = agent;
        roost-guest-agent-release = installer.release (
          map packagesFor [
            "aarch64"
            "x86_64"
          ]
        );
      };
    };
}
