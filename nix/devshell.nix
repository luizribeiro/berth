{ inputs, ... }:
{
  imports = [ inputs.git-hooks.flakeModule ];

  perSystem =
    {
      config,
      lib,
      pkgs,
      rustToolchain,
      ...
    }:
    let
      inherit (pkgs.stdenv.hostPlatform) isLinux rust;
      fastLinkEnv = {
        "CARGO_TARGET_${rust.cargoEnvVarTarget}_LINKER" = lib.getExe pkgs.clang;
        "CARGO_TARGET_${rust.cargoEnvVarTarget}_RUSTFLAGS" = "-C link-arg=-fuse-ld=mold";
      };
    in
    {
      pre-commit = {
        # checks.treefmt already runs the same formatters.
        check.enable = false;
        settings.hooks.treefmt.enable = true;
      };

      devShells.default = pkgs.mkShell {
        packages = [
          rustToolchain
          config.treefmt.build.wrapper
          # Editors run these formatters directly rather than through treefmt.
          config.treefmt.build.programs.nixfmt
          config.treefmt.build.programs.taplo
        ]
        ++ (with pkgs; [
          cargo-nextest
          openssh
          cargo-deny
          cargo-audit
          bacon
          just
          nodejs_24
          jq
          python3
        ])
        ++ lib.optional pkgs.stdenv.hostPlatform.isDarwin pkgs.flock
        ++ lib.optionals isLinux [
          pkgs.clang
          pkgs.mold
          # The conformance cases make images with qemu-img, which roost itself does not run.
          pkgs.qemu-utils
          # One test gets a disk out of a backup as somebody without roost does.
          pkgs.age
          pkgs.openssl
          pkgs.zstd
        ];
        env = lib.optionalAttrs isLinux fastLinkEnv;
        shellHook = config.pre-commit.installationScript;
      };
    };
}
