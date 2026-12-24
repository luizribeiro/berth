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
      };
    };
}
