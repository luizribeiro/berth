let
  # A path input would also copy the local Cargo target and node_modules into the store.
  source =
    if builtins.getEnv "ROOST_SOURCE" != "" then
      builtins.getEnv "ROOST_SOURCE"
    else
      builtins.getEnv "BERTH_SOURCE";
  project = builtins.getFlake (
    if source == "" then
      "git+file://${toString ../..}"
    else if builtins.pathExists (source + "/.git") then
      "git+file://${source}"
    else
      "path:${source}"
  );
  inherit (project.inputs.nixpkgs) lib;
  module = if project.nixosModules ? roost then "roost" else "berth";
  system = lib.nixosSystem {
    modules = [
      project.nixosModules.${module}
      { nixpkgs.hostPlatform = "x86_64-linux"; }
    ];
  };
  options = lib.optionAttrSetToDocList (lib.getAttrs [ module ] system.options.services);
in
map (
  opt:
  {
    inherit (opt) name type;
    description = opt.description or "";
  }
  // lib.optionalAttrs (opt ? default) { inherit (opt) default; }
  // lib.optionalAttrs (opt ? example) { inherit (opt) example; }
) (lib.filter (opt: opt.visible && !opt.internal) options)
