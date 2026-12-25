context@{ berth, ... }:
import ../guest/package/test.nix {
  image = berth.packages.alpine-cloud-image;
  package = "apk";
  update = "apk add --allow-untrusted";
  remove = "apk del berth-agent";
  installed = "apk info --installed berth-agent";
} context
