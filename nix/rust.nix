{ inputs, ... }:
{
  perSystem =
    { pkgs, ... }:
    let
      rustBin = inputs.rust-overlay.lib.mkRustBin { } pkgs;
      rustToolchain = rustBin.fromRustupToolchainFile ../rust-toolchain.toml;
    in
    {
      _module.args = { inherit rustToolchain; };
    };
}
