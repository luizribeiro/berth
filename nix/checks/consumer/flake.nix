# A flake that uses berth. The check `module-eval` evaluates it against this repository.
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    berth.url = "github:luizribeiro/berth";
  };

  outputs =
    { nixpkgs, berth, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};

      web = {
        cpu.vcpus = 2;
        memory.mib = 4096;
        disks.root = {
          source.image = "debian";
          size = 20;
        };
        nics.lan.forwards.https = {
          hostPort = 8443;
          guestPort = 443;
        };
      };
    in
    {
      nixosConfigurations.attic = nixpkgs.lib.nixosSystem {
        modules = [
          berth.nixosModules.berth
          {
            nixpkgs.hostPlatform = system;
            system.stateVersion = "26.11";
            boot.isContainer = true;

            services.berth = {
              enable = true;
              revokedKeys = [ "d_m4c4r4tgc3t6h5cvmyipbg2sga" ];

              images.debian = {
                source.url = "https://example.org/debian.qcow2";
                sha256 = "0000000000000000000000000000000000000000000000000000000000000000";
                format = "qcow2";
              };
              vms.web.spec = web;

              users.ana.spec = { };
              roles.starter.spec.privileges = [
                "vm.read"
                "vm.power"
              ];
              acl.ana-starts-web.spec = {
                path = "/projects/default";
                subject.user = "ana";
                role = "starter";
              };
            };
          }
        ];
      };

      packages.${system} = {
        image = berth.lib.mkGuestImage {
          inherit system;
          modules = [ { services.nginx.enable = true; } ];
        };
        vm = pkgs.writeText "web.json" (berth.lib.mkVm web);
        manifest = pkgs.writeText "manifest.json" (
          berth.lib.mkManifest {
            projects.lab.spec = { };
            vms.web = {
              project = "lab";
              spec = web;
            };
          }
        );
      };
    };
}
