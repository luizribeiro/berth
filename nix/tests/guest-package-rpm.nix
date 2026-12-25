context@{ berth, ... }:
import ../guest/package/test.nix {
  image = berth.packages.fedora-cloud-image;
  package = "rpm";
  update = "rpm --upgrade --nosignature";
  remove = "dnf remove --assumeyes berth-agent";
  installed = "rpm --verify berth-agent && test $(getenforce) = Enforcing";
} context
