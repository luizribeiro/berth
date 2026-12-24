{
  perSystem =
    { berthBuild, ... }:
    let
      berth = berthBuild {
        crates = [ "berth" ];
        meta.mainProgram = "berth";
      };
    in
    {
      packages = {
        inherit berth;
        default = berth;
      };
      checks = { inherit berth; };
    };
}
