# A flake that uses roost. The check `module-eval` evaluates it against this repository.
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    roost.url = "github:luizribeiro/roost";
  };

  outputs =
    { nixpkgs, roost, ... }:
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
          roost.nixosModules.roost
          {
            nixpkgs.hostPlatform = system;
            system.stateVersion = "26.11";
            boot.isContainer = true;

            services.roost = {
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
        image = roost.lib.mkGuestImage {
          inherit system;
          modules = [ { services.nginx.enable = true; } ];
        };
        vm = pkgs.writeText "web.json" (roost.lib.mkVm web);
        manifest = pkgs.writeText "manifest.json" (
          roost.lib.mkManifest {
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
