{ inputs, ... }:
{
  imports = [ inputs.treefmt-nix.flakeModule ];

  perSystem =
    { lib, rustToolchain, ... }:
    {
      treefmt.programs = {
        nixfmt.enable = true;
        rustfmt = {
          enable = true;
          package = rustToolchain;
          inherit ((lib.importTOML ../Cargo.toml).workspace.package) edition;
        };
        taplo.enable = true;
        deadnix.enable = true;
        statix.enable = true;
      };
    };
}
