{
  perSystem =
    {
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
      devShells.default = pkgs.mkShell {
        packages = [
          rustToolchain
        ]
        ++ (with pkgs; [
          cargo-nextest
          cargo-deny
          cargo-audit
          bacon
          just
          jq
        ])
        ++ lib.optionals isLinux [
          pkgs.clang
          pkgs.mold
        ];
        env = lib.optionalAttrs isLinux fastLinkEnv;
      };
    };
}
