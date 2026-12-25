# Inputs of the end-to-end tests. Never part of `nix flake check`.
{
  perSystem =
    { lib, pkgs, ... }:
    {
      packages = lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
        # An independent reader of the seeds that berth writes.
        inherit (pkgs) xorriso;
        debian-cloud-image = pkgs.fetchurl {
          url = "https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2";
          sha256 = "439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369";
        };
        fedora-cloud-image = pkgs.fetchurl {
          url = "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2";
          sha256 = "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0";
        };
        # Arch deletes an image after about three months.
        arch-cloud-image = pkgs.fetchurl {
          url = "https://geo.mirror.pkgbuild.com/images/v20261215.640028/Arch-Linux-x86_64-cloudimg-20261215.640028.qcow2";
          sha256 = "3de1de012f79d1a1f7b06be245563f37074f02502361016419e3dcb35e64cb29";
        };
        alpine-cloud-image = pkgs.fetchurl {
          url = "https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/cloud/alpine-3.25.1-x86_64-cloudinit-r0.qcow2";
          sha512 = "4d63904efaf98fa2ac46b15a5ba5260e961e8638c328705ff410aa7246211d4c68c91b736d2a442b562cf3521ea7428b107a08d97b7de60db2610db8fd5bf641";
        };
      };
    };
}
