{
  lib,
  pkgs,
  linux ? null,
}:
let
  declarations = {
    node.name = "studio";
    node.limits.vm.memoryMib = 4096;
    node.storageRoots = [ "/srv/guests" ];
    volumes.data.spec.size = 8;
    vms.web.spec = {
      placement.profile = "arm64-linux-v1";
      cpu.vcpus = 2;
    };
    prune = false;
  };
  settings = {
    enable = true;
    instance = "sample";
    stateHome = "/Users/example/.local/state";
    runtimeDir = "/Users/example/.run";
    kernel = "/images/Linux Image";
    initrd = "/images/initrd";
  };
  qemu = {
    qemu = "/tools/qemu-system-aarch64";
    ovmfCode = "/images/code";
    ovmfVars = "/images/vars";
  };
  packages = {
    roost-node-dist = pkgs.emptyDirectory;
    roost-dist = pkgs.writeShellScriptBin "roost" "exit 1";
  };
  darwinModules =
    (import ../darwin.nix { self.packages.aarch64-darwin = packages; }).flake.darwinModules;
  evaluateModules =
    extraModules:
    (lib.evalModules {
      specialArgs.pkgs =
        if linux == null then
          pkgs
        else
          pkgs
          // {
            stdenv.hostPlatform = {
              system = "aarch64-darwin";
              isDarwin = true;
            };
          };
      modules = [
        {
          options = {
            environment.systemPackages = lib.mkOption {
              type = lib.types.listOf lib.types.package;
              default = [ ];
            };
            assertions = lib.mkOption {
              type = lib.types.listOf lib.types.attrs;
              default = [ ];
            };
            launchd.user.agents = lib.mkOption {
              type = lib.types.attrsOf (
                lib.types.submodule {
                  config._module.freeformType = lib.types.attrs;
                  options.serviceConfig = lib.mkOption {
                    type = lib.types.submodule {
                      config._module.freeformType = lib.types.attrs;
                      options.ProgramArguments = lib.mkOption { type = lib.types.listOf lib.types.str; };
                    };
                  };
                }
              );
              default = { };
            };
          };
        }
      ]
      ++ extraModules;
    }).config;
  evaluate =
    values:
    evaluateModules [
      darwinModules.roost
      { services.roost = values; }
    ];
  legacy = evaluateModules [
    darwinModules.berth
    { services.berth = settings; }
  ];
  dual = evaluateModules [
    darwinModules.roost
    darwinModules.berth
    { services.berth = settings // declarations; }
  ];
  valid = cfg: lib.all (test: test.assertion) cfg.assertions;
  direct = evaluate settings;
  declared = evaluate (settings // declarations);
  converge = cfg: cfg.launchd.user.agents.berth-converge.serviceConfig;
  apply = (converge declared).ProgramArguments;
  manifest = declared.services.roost.node.manifest;
  node = (agent declared).environment.BERTH_NODE_CONFIG;
  efi = removeAttrs settings [
    "kernel"
    "initrd"
  ];
  withQemu = backends: evaluate (efi // qemu // { inherit backends; });
  mixed = withQemu [
    "qemu"
    "vz"
  ];
  single = withQemu [ "qemu" ];
  reversed = withQemu [
    "vz"
    "qemu"
  ];
  rejected = extra: !(valid (evaluate (settings // extra)));
  automatic = evaluate (builtins.removeAttrs settings [ "runtimeDir" ]);
  runtime = length: "/${lib.concatStrings (lib.replicate length "x")}";
  agent = cfg: cfg.launchd.user.agents.berth;
  args = cfg: (agent cfg).serviceConfig.ProgramArguments;
  bundle = cfg: (agent cfg).environment.BERTH_BUNDLE;
in
assert (evaluate { }).launchd.user.agents == { };
assert lib.all valid [
  direct
  (evaluate efi)
  (evaluate (settings // qemu))
  mixed
  single
  reversed
];
assert valid declared;
assert legacy.launchd.user.agents == direct.launchd.user.agents;
assert legacy.services.roost.instance == settings.instance;
assert dual.launchd.user.agents == declared.launchd.user.agents;
assert dual.environment.systemPackages == declared.environment.systemPackages;
assert valid automatic;
assert !(automatic.launchd.user.agents.berth.environment ? XDG_RUNTIME_DIR);
assert !(automatic.launchd.user.agents.berth-converge.environment ? XDG_RUNTIME_DIR);
assert direct.launchd.user.agents.berth.environment.XDG_RUNTIME_DIR == settings.runtimeDir;
assert direct.launchd.user.agents.berth-converge.environment.XDG_RUNTIME_DIR == settings.runtimeDir;
assert lib.head (args declared) == "${packages.roost-node-dist}/bin/berthd";
assert lib.head apply == "${packages.roost-dist}/bin/roost";
assert declared.environment.systemPackages == [ packages.roost-dist ];
assert builtins.elem "--prune" (converge direct).ProgramArguments;
assert (converge direct).Umask == 63 && (agent direct).serviceConfig.Umask == 63;
assert
  direct.launchd.user.agents.berth-converge.environment.STATE_DIRECTORY
  == "${settings.stateHome}/berth/sample/converge";
assert rejected { runtimeDir = settings.stateHome; };
assert rejected { stateHome = "${settings.runtimeDir}/persistent"; };
assert
  lib.tail apply == [
    "--instance"
    "sample"
    "apply"
    "--file"
    manifest
    "--manager"
    "nix"
    "--timeout"
    "15m"
    "--require-node-manifest"
  ];
assert (converge declared).KeepAlive.SuccessfulExit == false;
assert rejected { node.localAdmins = [ 501 ]; };
assert rejected {
  node.fleet.joinTokenFile = "/run/invite";
  users.ana.spec = { };
};
assert
  linux == null
  || manifest == toString (linux declarations).environment.etc."berth/manifest.json".source;
assert lib.last (args direct) == "vz";
assert lib.last (args mixed) == "qemu,vz";
assert lib.last (args reversed) == "vz,qemu";
assert lib.last (args single) == "qemu";
assert (agent direct).environment.BERTH_INSTANCE == settings.instance;
assert (agent direct).environment.BERTH_MODE == "user";
assert rejected { backends = [ ]; };
assert rejected {
  backends = [
    "vz"
    "vz"
  ];
};
assert rejected { initrd = null; };
assert rejected { kernel = null; };
assert rejected { backends = [ "qemu" ]; };
assert rejected { inherit (qemu) qemu; };
assert !(rejected { runtimeDir = runtime 33; });
assert rejected { runtimeDir = runtime 34; };
pkgs.runCommand "berth-darwin-module" { } ''
  grep -Fx 'kernel = "/images/Linux Image"' ${bundle direct}
  grep -Fx 'initrd = "/images/initrd"' ${bundle direct}
  if grep -q 'qemu' ${bundle direct}; then exit 1; fi
  grep -Fx 'vz = "${pkgs.emptyDirectory}/bin/berth-vz"' ${bundle single}
  grep -Fx 'vmm-proxy = "${pkgs.emptyDirectory}/bin/berth-vmm-proxy"' ${bundle single}
  if grep -Eq 'kernel|initrd' ${bundle mixed}; then exit 1; fi
  grep -Fx 'qemu = "/tools/qemu-system-aarch64"' ${bundle mixed}
  grep -Fx 'ovmf-code = "/images/code"' ${bundle mixed}
  grep -Fx 'ovmf-vars = "/images/vars"' ${bundle mixed}
  grep -F 'memoryMib = 4096' ${node}
  grep -F 'manifest = "${manifest}"' ${node}
  grep -F 'arm64-linux-v1' ${manifest}
  touch "$out"
''
